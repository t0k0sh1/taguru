//! `taguru export`: one `context` back out as the same JSONL batch
//! stream `taguru import` and `POST /import` apply — the portable
//! backup the raw file family cannot be (images are
//! version-specific and must be copied as a consistent set; a batch
//! stream is plain text with a documented contract, readable by any
//! future taguru and by anything else that speaks JSON Lines).
//!
//! One `context` renders as one stream: one batch per source (sorted by
//! source id), the first batch carrying the `context`'s create block
//! (description, pinned, floors), the last batch carrying the alias
//! table. Re-importing the stream is idempotent — each batch is one
//! source's complete truth, applied retract-first, exactly like any
//! other import. Restoring into a live `context` is therefore a
//! per-source sync: sources present in the stream are replaced,
//! sources that exist only in the `context` survive. A restore that
//! must equal the snapshot exactly starts from a deleted (or fresh)
//! `context`.
//!
//! A FULL export (no CONTEXT arguments) also writes every `group` as
//! `{out}/{id}.group.jsonl` — one `group` record each, the
//! `group`'s complete truth the way a batch is a source's. Import
//! applies `group` records after every batch of its run, so the files
//! restore in any order; re-importing one REPLACES the record, the
//! same idempotence one storey up. A subset export (explicit CONTEXT
//! arguments) writes no `groups`: a `group`'s truth spans `contexts` the
//! subset may not carry, and a partial truth would shrink the `group`
//! on restore.
//!
//! Fidelity notes, all deliberate:
//! - An attribution asserted `count` times re-renders as `count`
//!   association lines of its average weight, so corroboration
//!   counts survive the round trip (weights re-accumulate to the
//!   original sum, within float re-addition error).
//! - Weight contributed by sourceless writes (`associate` without a
//!   source — possible over the API, never produced by extract or
//!   import) cannot ride in a per-source batch honestly, so it lands
//!   in a reserved batch whose source id is `export:unsourced`; the
//!   numbers survive, and the attribution says where they came from.
//!   Import stamps that reserved id onto the batch's lines, so the
//!   restored `context` carries a real `export:unsourced` attribution —
//!   which the next export folds straight back into the sourceless
//!   batch rather than refusing, making the stream an exact fixed
//!   point across repeated round trips.
//! - Fully retracted edges (count 0) render as nothing — an
//!   export/import round trip sheds the dead records the append-only
//!   image keeps, so it doubles as offline compaction.
//! - An alias whose canonical no longer carries any live association
//!   is dropped (and counted): the import contract interns canonicals
//!   through association lines, and an edgeless canonical has none to
//!   ride in on.
//! - Reader annotations (ADR 0067) ride their source's batch after its
//!   passage lines, whole: id, time, author, and the hash of the text
//!   each was written against, so a stale note stays stale. Import adds
//!   only ids the `context` does not hold, so a repeat adds nothing and
//!   a restore never rewrites a standing note.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::BufRead;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;

use taguru::context::{Association, UNSOURCED_SOURCE};
use taguru::deadline::{Deadline, DeadlineExceeded};

use crate::groups::StoredGroup;
use crate::passages::{Annotation, PassageRecord};
use crate::registry::{AccessError, AppState, ContextMeta};
use crate::remote::{Api, ContextPresence};

const USAGE: &str = "\
usage: taguru export [--config FILE] [--url URL] --out DIR [ID...]

Writes each context back out as a JSONL source stream —
{out}/{name}.jsonl, its display name as a file stem ({name}.{id}.jsonl
when several exported contexts share the name, or when their names
differ only in letter case and DIR's filesystem ignores case; also when
{name}.jsonl holds the backup of another context that is not known to be
deleted, which is kept), the
exact format `taguru import` and POST /import apply. A context's own
schema (ADR 0009 §13) rides inside that same stream as one schema
record — no separate file — when the context has one installed and its
mode is not \"off\". No ID arguments means every context, plus every group as
{out}/{id}.group.jsonl (one group record each, named by the group's
id; import
restores groups after every source and schema, so the files re-apply
in any order). A full export owns DIR's *.jsonl files: one left by a
previous export whose context or group no longer exists is removed,
so importing DIR never resurrects a deleted entity; with --url, a file
whose context the key's grant may be hiding is kept and named, and so is
a group file that lists such a context; only the contexts it lists that
are confirmed to be deleted are taken out of it, and its child groups
become the group's current ones.
Without an older group file, the record a key gets lists only the member
contexts its grant covers.
Naming context IDs exports just those, groups omitted and nothing
removed, except an exported context's older {name}.{id}.jsonl when its
new stream goes to {name}.jsonl.
Re-importing a stream is idempotent (per-source retract-then-apply;
per-group replace); `taguru import --dry-run` validates an exported
file without touching anything.

Without --url: reads TAGURU_DATA_DIR directly, offline (the server
must not be running; the directory lock enforces it).

  --out DIR    where the streams land (created if missing)
  --config F   read KEY=VALUE environment from F (same dialect as serve)

  --url URL    export from a RUNNING server instead of the local data
               directory: GET /contexts and GET /groups are enumerated
               (keyset-paged) and each item is fetched from
               GET /contexts/{id}/export / GET /groups/{id}/export
               — the same files land in --out. Auth rides
               TAGURU_API_TOKEN (or the first name:token entry of
               TAGURU_API_TOKENS), the same variables the server
               itself reads; a URL carrying user:password@ is refused.
               Each context's own stream is internally consistent, but
               the run is NOT a point-in-time snapshot across
               contexts — two contexts fetched seconds apart may not
               reflect the same instant. An operator needing a true
               point-in-time snapshot across the whole server already
               has one: the replication bucket (TAGURU_REPLICATE_URL)
               plus `taguru restore`, which this flag does not
               replace. In CI, name the target per invocation rather
               than reading it from the environment inside the CLI:
                 taguru export --url \"$TAGURU_URL\" --out backups/
";

/// Reserved source id for the header-only batch an otherwise-empty
/// `context` exports — a batch stream must carry at least one header
/// for the create block to ride on.
pub(crate) const EMPTY_SOURCE: &str = "export:empty";

/// Everything one `context`'s stream is rendered from, materialized
/// under a single registry fence so the graph half cannot shear
/// against the passage half (see [`AppState::export_context`]).
pub(crate) struct ExportSnapshot {
    /// The display name — what the first batch's create block carries,
    /// so a restore onto a server that lacks the id mints the context
    /// under its own name (#965).
    pub(crate) name: String,
    pub(crate) meta: ContextMeta,
    pub(crate) associations: Vec<Association>,
    /// (alias, canonical) pairs, concept namespace.
    pub(crate) concept_aliases: Vec<(String, String)>,
    /// (alias, canonical) pairs, label namespace.
    pub(crate) label_aliases: Vec<(String, String)>,
    pub(crate) passages: Vec<(String, Arc<PassageRecord>)>,
    /// Reader annotations by source, in write order (ADR 0067).
    pub(crate) annotations: BTreeMap<String, Vec<Annotation>>,
    /// The installed schema, if any — `render` emits a `schema`
    /// record for it only when `mode != off` (ADR 0009 §13): a schema
    /// left in `off` while its types are drafted is not carried across
    /// export/restore, the same way `mode: off` is indistinguishable
    /// from "no schema" everywhere else in this module.
    pub(crate) schema: Option<crate::schema::SchemaDocument>,
}

/// What [`render`] accomplished, for the CLI report and tests.
#[cfg_attr(test, derive(Debug))]
pub(crate) struct Rendered {
    pub(crate) stream: String,
    pub(crate) batches: usize,
    pub(crate) association_lines: usize,
    pub(crate) aliases: usize,
    /// Aliases whose canonical had no live association to intern it —
    /// see the module doc. Surfaced so the loss is a number, never
    /// silent.
    pub(crate) aliases_dropped: usize,
    pub(crate) passages: usize,
    pub(crate) annotations: usize,
}

#[derive(Serialize)]
struct HeaderLine<'a> {
    #[serde(rename = "type")]
    record_type: &'static str,
    version: &'static str,
    id: &'a str,
    context_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    create: Option<CreateLine<'a>>,
}

#[derive(Clone, Copy, Serialize)]
struct CreateLine<'a> {
    name: &'a str,
    description: &'a str,
    #[serde(skip_serializing_if = "is_false")]
    pinned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    dice_floor: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    semantic_floor: Option<f32>,
}

fn is_false(flag: &bool) -> bool {
    !flag
}

#[derive(Serialize)]
struct PassageLine<'a> {
    passage: &'a str,
    /// Source metadata (#167), omitted when absent so pre-metadata
    /// consumers keep parsing and the stream stays a fixed point.
    /// `stored_at` is exported so a restore preserves when the source
    /// was ORIGINALLY stored — import re-stamps only when this is
    /// absent (a pre-metadata export).
    #[serde(skip_serializing_if = "Option::is_none")]
    stored_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<u64>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    tags: &'a [String],
}

#[derive(Serialize)]
struct QuestionLine<'a> {
    paragraph: u32,
    question: &'a str,
}

#[derive(Serialize)]
struct SectionLine<'a> {
    paragraph: u32,
    section: &'a str,
}

#[derive(Serialize)]
struct LocatorLine<'a> {
    paragraph: u32,
    locator: &'a crate::passages::Locator,
}

/// A reader annotation (ADR 0067), whole: import restores it with
/// its id, time, author and the hash of the text it was written
/// against, so a stale note stays stale and a repeat import adds
/// nothing.
#[derive(Serialize)]
struct AnnotationLine<'a> {
    annotation: &'a str,
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    paragraph: Option<u32>,
    text_sha256: &'a str,
    created_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<&'a str>,
}

#[derive(Serialize)]
struct AssociationLine<'a> {
    subject: &'a str,
    label: &'a str,
    object: &'a str,
    weight: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    paragraph: Option<u32>,
}

#[derive(Serialize)]
struct AliasLine<'a> {
    alias: &'a str,
    canonical: &'a str,
    kind: &'a str,
}

/// The `schema` record — [`crate::ingest`] parses the same
/// shape. Unlike [`GroupLine`], every field is required on the wire
/// (no `skip_serializing_if`): this mirrors [`crate::schema::
/// SchemaDocument`]'s own at-rest posture, where a missing field is a
/// parse refusal rather than a silently-defaulted one (ADR 0009 §13's
/// `deny_unknown_fields` promise applies symmetrically to fields that
/// go missing, not only ones that show up uninvited).
#[derive(Serialize)]
struct SchemaLine<'a> {
    #[serde(rename = "type")]
    record_type: &'static str,
    version: &'static str,
    context_id: &'a str,
    mode: crate::schema::SchemaMode,
    closed_labels: bool,
    types: &'a BTreeMap<String, crate::schema::TypeDef>,
    relations: &'a BTreeMap<String, crate::schema::RelationDef>,
}

/// Renders one `context`'s schema as its import-stream record: one
/// `schema` line, newline-terminated. [`render`] calls this
/// only for a schema whose `mode != off` (see [`ExportSnapshot::
/// schema`]'s doc); `import --url`'s remote chunk packer
/// (`src/ingest.rs`) calls it directly to re-render a parsed record
/// for the wire, the same way it re-renders `group` records via
/// [`render_group`].
pub(crate) fn render_schema(context_id: &str, document: &crate::schema::SchemaDocument) -> String {
    let mut line = String::new();
    push_line(
        &mut line,
        &SchemaLine {
            record_type: "schema",
            version: crate::format::FORMAT_VERSION,
            context_id,
            mode: document.mode,
            closed_labels: document.closed_labels,
            types: &document.types,
            relations: &document.relations,
        },
    );
    line
}

/// The `group` record — [`crate::ingest`] parses the same
/// shape. Empty fields are omitted and read back as empty, so the
/// round trip is exact.
#[derive(Serialize)]
struct GroupLine<'a> {
    #[serde(rename = "type")]
    record_type: &'static str,
    version: &'static str,
    id: &'a str,
    name: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    description: &'a str,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    context_ids: &'a BTreeSet<String>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    group_ids: &'a BTreeSet<String>,
}

/// Renders one `group` as its import-stream record: one `group`
/// line, newline-terminated — the `group`'s complete truth, so
/// re-importing REPLACES the record (a restore, never a merge) — under
/// the record's own id, wherever it is imported (#996).
pub(crate) fn render_group(record: &StoredGroup) -> String {
    let mut line = String::new();
    push_line(
        &mut line,
        &GroupLine {
            record_type: "group",
            version: crate::format::FORMAT_VERSION,
            id: &record.id,
            name: &record.name,
            description: &record.description,
            context_ids: &record.context_ids,
            group_ids: &record.group_ids,
        },
    );
    line
}

/// Filters a snapshot down to the named sources — the promote verb's
/// half of "export → filter → re-head → import" (ADR 0018). Each
/// association keeps only the named sources' live attributions, its
/// `count`/`weight` recomputed from what is kept so [`render`]'s
/// residual arithmetic finds nothing unsourced (the reserved
/// `export:unsourced` batch cannot travel with a promotion); edges
/// left with no attribution drop. Passages filter by source id.
/// Aliases pass through untouched — [`render`]'s own live-canonical
/// rule already drops the ones the kept slice no longer interns, with
/// the dropped count reported, not silent. The schema is cleared: a
/// promotion must never install the scratch's schema into the
/// destination, whose own installed schema judges the incoming
/// batches instead.
pub(crate) fn filter_to_sources(
    snapshot: ExportSnapshot,
    sources: &BTreeSet<String>,
) -> ExportSnapshot {
    let associations = snapshot
        .associations
        .into_iter()
        .filter_map(|mut association| {
            association.attributions.retain(|attribution| {
                attribution.count > 0 && sources.contains(&attribution.source)
            });
            let count: u64 = association
                .attributions
                .iter()
                .map(|attribution| attribution.count)
                .sum();
            if count == 0 {
                return None;
            }
            let sum: f64 = association
                .attributions
                .iter()
                .map(|attribution| attribution.weight)
                .sum();
            association.count = count;
            association.weight = sum / count as f64;
            Some(association)
        })
        .collect();
    ExportSnapshot {
        name: snapshot.name,
        meta: snapshot.meta,
        associations,
        concept_aliases: snapshot.concept_aliases,
        label_aliases: snapshot.label_aliases,
        passages: snapshot
            .passages
            .into_iter()
            .filter(|(source, _)| sources.contains(source))
            .collect(),
        annotations: snapshot
            .annotations
            .into_iter()
            .filter(|(source, _)| sources.contains(source))
            .collect(),
        schema: None,
    }
}

/// The source ids a snapshot actually holds — a passage, or a LIVE
/// attribution (count-0 rows are retraction residue, not presence).
/// The promote verb's existence check (ADR 0018): a requested id
/// absent from this set refuses the request rather than silently
/// no-opping under retract-then-apply.
pub(crate) fn available_sources(snapshot: &ExportSnapshot) -> BTreeSet<&str> {
    snapshot
        .passages
        .iter()
        .map(|(source, _)| source.as_str())
        .chain(snapshot.associations.iter().flat_map(|association| {
            association
                .attributions
                .iter()
                .filter(|attribution| attribution.count > 0)
                .map(|attribution| attribution.source.as_str())
        }))
        .collect()
}

/// One source's share of the stream, accumulated before rendering.
#[derive(Default)]
struct Bucket<'a> {
    lines: Vec<AssociationLine<'a>>,
    passage: Option<&'a PassageRecord>,
}

/// Renders one `context`'s snapshot as the import batch stream. The
/// only refusal is a real source colliding with a reserved id, or
/// `deadline` running out partway through — checked once per
/// association, passage, and alias, once per output batch, and (via
/// [`DEADLINE_CHECK_STRIDE`]) periodically inside the three loops a
/// single association's uncapped `count` can otherwise blow past all
/// of those: [`push_assertions`]'s line expansion,
/// [`strip_orphan_locators`]'s walk, and this function's per-bucket
/// line serialization. So a `context` large enough to make
/// rendering itself slow cannot run past its budget, whether that size
/// comes from many associations or one association corroborated many
/// times over. `snapshot` is already fully materialized by the time
/// this runs (see `AppState::export_context`), so a deadline that is
/// already tight when this is called cannot shorten that collection.
pub(crate) fn render(
    context_id: &str,
    snapshot: &ExportSnapshot,
    deadline: Deadline,
) -> Result<Rendered, String> {
    let mut buckets: BTreeMap<&str, Bucket> = BTreeMap::new();
    // Names that will be interned by an exported association line —
    // what an alias's canonical must be among to survive the trip.
    let mut live_concepts: BTreeSet<&str> = BTreeSet::new();
    let mut live_labels: BTreeSet<&str> = BTreeSet::new();

    for association in &snapshot.associations {
        if deadline.expired() {
            return Err(DeadlineExceeded.to_string());
        }
        if association.count == 0 {
            // Every assertion was retracted; the edge is dead space the
            // append-only image keeps and the export sheds.
            continue;
        }
        live_concepts.insert(&association.subject);
        live_concepts.insert(&association.object);
        live_labels.insert(&association.label);
        let mut attributed_count = 0u64;
        let mut attributed_sum = 0.0f64;
        for attribution in &association.attributions {
            if attribution.count == 0 {
                continue;
            }
            // UNSOURCED_SOURCE is what THIS renderer names sourceless
            // weight, so an attribution already carrying it is the round
            // trip coming back around (export → import stamps the batch's
            // reserved id onto the line). Fold it back into the residual
            // by NOT counting it as attributed — the residual push below
            // re-emits it under the same reserved id, making export an
            // exact fixed point instead of a one-way door that refuses
            // its own output. (A genuine, manually-created source
            // colliding with the id lands here too and is likewise
            // treated as sourceless — the id means what it says.)
            if attribution.source == UNSOURCED_SOURCE {
                continue;
            }
            // EMPTY_SOURCE only ever labels a header-only batch, which
            // carries no associations, so it can never arrive here from a
            // round trip — only a manual write could, and merging real
            // weight into the empty-context sentinel would be a lie.
            if attribution.source == EMPTY_SOURCE {
                return Err(format!(
                    "source id '{EMPTY_SOURCE}' is reserved by export — rename the source \
                     and re-export"
                ));
            }
            attributed_count += attribution.count;
            attributed_sum += attribution.weight;
            push_assertions(
                buckets.entry(&attribution.source).or_default(),
                association,
                attribution.weight,
                attribution.count,
                attribution.paragraph,
                deadline,
            )?;
        }
        // Whatever the edge's total says beyond the attributed share
        // came in without a source — including any UNSOURCED_SOURCE
        // attribution folded back in just above.
        let residual_count = association.count.saturating_sub(attributed_count);
        if residual_count > 0 {
            let residual_sum = association.weight * association.count as f64 - attributed_sum;
            push_assertions(
                buckets.entry(UNSOURCED_SOURCE).or_default(),
                association,
                residual_sum,
                residual_count,
                None,
                deadline,
            )?;
        }
    }

    for (source, record) in &snapshot.passages {
        if deadline.expired() {
            return Err(DeadlineExceeded.to_string());
        }
        if source == UNSOURCED_SOURCE || source == EMPTY_SOURCE {
            return Err(format!(
                "source id '{source}' is reserved by export — rename the source and re-export"
            ));
        }
        buckets.entry(source).or_default().passage = Some(record);
    }
    strip_orphan_locators(&mut buckets, deadline)?;

    let mut aliases: Vec<AliasLine> = Vec::new();
    let mut aliases_dropped = 0usize;
    for (alias, canonical) in &snapshot.concept_aliases {
        if deadline.expired() {
            return Err(DeadlineExceeded.to_string());
        }
        if live_concepts.contains(canonical.as_str()) {
            aliases.push(AliasLine {
                alias,
                canonical,
                kind: "concept",
            });
        } else {
            aliases_dropped += 1;
        }
    }
    for (alias, canonical) in &snapshot.label_aliases {
        if deadline.expired() {
            return Err(DeadlineExceeded.to_string());
        }
        if live_labels.contains(canonical.as_str()) {
            aliases.push(AliasLine {
                alias,
                canonical,
                kind: "label",
            });
        } else {
            aliases_dropped += 1;
        }
    }

    let create = CreateLine {
        name: &snapshot.name,
        description: &snapshot.meta.description,
        pinned: snapshot.meta.pinned,
        dice_floor: snapshot.meta.dice_floor,
        semantic_floor: snapshot.meta.semantic_floor,
    };

    let mut stream = String::new();
    // The schema, if any, rides first — a preamble ahead of every
    // batch, so a restore always knows the context's constraints
    // before any association line that might assert against them
    // (ADR 0009 §13). `mode: off` is not exported — see
    // [`ExportSnapshot::schema`]'s doc.
    if let Some(document) = &snapshot.schema
        && document.mode != crate::schema::SchemaMode::Off
    {
        stream.push_str(&render_schema(context_id, document));
    }
    let mut association_lines = 0usize;
    let mut passages = 0usize;
    let mut annotations = 0usize;
    let batch_count = buckets.len().max(1);
    if buckets.is_empty() {
        // Nothing to carry the create block: emit a header-only batch
        // under the reserved empty id (its retract-first is a no-op).
        push_line(
            &mut stream,
            &HeaderLine {
                record_type: "source",
                version: crate::format::FORMAT_VERSION,
                id: EMPTY_SOURCE,
                context_id,
                create: Some(create),
            },
        );
    } else {
        for (index, (source, bucket)) in buckets.iter().enumerate() {
            if deadline.expired() {
                return Err(DeadlineExceeded.to_string());
            }
            push_line(
                &mut stream,
                &HeaderLine {
                    record_type: "source",
                    version: crate::format::FORMAT_VERSION,
                    id: source,
                    context_id,
                    create: (index == 0).then_some(create),
                },
            );
            if let Some(record) = bucket.passage {
                passages += 1;
                push_line(
                    &mut stream,
                    &PassageLine {
                        passage: &record.text,
                        stored_at: record.meta.stored_at,
                        date: record.meta.date,
                        tags: &record.meta.tags,
                    },
                );
                for (paragraph, question) in &record.questions {
                    push_line(
                        &mut stream,
                        &QuestionLine {
                            paragraph: *paragraph,
                            question,
                        },
                    );
                }
                for (paragraph, section) in &record.sections {
                    push_line(
                        &mut stream,
                        &SectionLine {
                            paragraph: *paragraph,
                            section,
                        },
                    );
                }
                for (paragraph, locator) in &record.locators {
                    push_line(
                        &mut stream,
                        &LocatorLine {
                            paragraph: *paragraph,
                            locator,
                        },
                    );
                }
                annotations += push_annotations(
                    &mut stream,
                    snapshot.annotations.get(*source).map_or(&[], Vec::as_slice),
                    deadline,
                )?;
            }
            association_lines += bucket.lines.len();
            for (line_index, line) in bucket.lines.iter().enumerate() {
                if (line_index as u64).is_multiple_of(DEADLINE_CHECK_STRIDE) && deadline.expired() {
                    return Err(DeadlineExceeded.to_string());
                }
                push_line(&mut stream, line);
            }
            if index + 1 == batch_count {
                for alias in &aliases {
                    push_line(&mut stream, alias);
                }
            }
        }
    }

    Ok(Rendered {
        stream,
        batches: batch_count,
        association_lines,
        aliases: aliases.len(),
        aliases_dropped,
        passages,
        annotations,
    })
}

/// A source's annotations, after its passage's lines: a note attaches
/// to a stored passage, so import refuses one in a batch without it.
fn push_annotations(
    stream: &mut String,
    annotations: &[Annotation],
    deadline: Deadline,
) -> Result<usize, String> {
    for (index, annotation) in annotations.iter().enumerate() {
        if (index as u64).is_multiple_of(DEADLINE_CHECK_STRIDE) && deadline.expired() {
            return Err(DeadlineExceeded.to_string());
        }
        push_line(
            stream,
            &AnnotationLine {
                annotation: &annotation.body,
                id: &annotation.id,
                paragraph: annotation.paragraph,
                text_sha256: &annotation.text_sha256,
                created_at: annotation.created_at,
                author: annotation.author.as_deref(),
            },
        );
    }
    Ok(annotations.len())
}

/// How often a `count`-bounded loop rechecks `deadline` instead of on
/// every iteration — `Instant::now()` is cheap but not free, and a
/// single edge's `count` (or a bucket's accumulated line total) is
/// otherwise the only unit of work between the association-level
/// checks around these loops' callers.
const DEADLINE_CHECK_STRIDE: u64 = 4096;

/// A paragraph locator names a spot in its source's passage, and
/// import refuses one in a batch with no passage line. A source the
/// graph attributes with a locator but that never stored a passage
/// (a bare `POST associations` naming a paragraph) would otherwise
/// render a stream its own import refuses — a backup that does not
/// restore. The locator points at nothing, so it is dropped. A
/// passage-less bucket's line count is as unbounded as the `count`s
/// that filled it, so this walk checks `deadline` every
/// [`DEADLINE_CHECK_STRIDE`] lines like the other per-line loops.
fn strip_orphan_locators(
    buckets: &mut BTreeMap<&str, Bucket<'_>>,
    deadline: Deadline,
) -> Result<(), String> {
    for bucket in buckets.values_mut() {
        if bucket.passage.is_none() {
            for (line_index, line) in bucket.lines.iter_mut().enumerate() {
                if (line_index as u64).is_multiple_of(DEADLINE_CHECK_STRIDE) && deadline.expired() {
                    return Err(DeadlineExceeded.to_string());
                }
                line.paragraph = None;
            }
        }
    }
    Ok(())
}

/// Re-renders one attribution as `count` assertion lines of its
/// average weight; the paragraph locator rides the first line only
/// (attribution locators are first-write-wins, so that reproduces
/// the stored one). `count` is a stored `u64` with no upper bound, so
/// this checks `deadline` on its own instead of trusting the
/// once-per-association check in its caller to bound it.
fn push_assertions<'a>(
    bucket: &mut Bucket<'a>,
    association: &'a Association,
    sum: f64,
    count: u64,
    paragraph: Option<u32>,
    deadline: Deadline,
) -> Result<(), String> {
    let weight = sum / count as f64;
    for index in 0..count {
        if index.is_multiple_of(DEADLINE_CHECK_STRIDE) && deadline.expired() {
            return Err(DeadlineExceeded.to_string());
        }
        bucket.lines.push(AssociationLine {
            subject: &association.subject,
            label: &association.label,
            object: &association.object,
            weight,
            paragraph: (index == 0).then_some(paragraph).flatten(),
        });
    }
    Ok(())
}

fn push_line(stream: &mut String, line: &impl Serialize) {
    stream.push_str(&serde_json::to_string(line).expect("export lines serialize infallibly"));
    stream.push('\n');
}

pub(crate) fn run(args: &[String]) -> i32 {
    let mut out: Option<PathBuf> = None;
    let mut config: Option<PathBuf> = None;
    let mut url: Option<String> = None;
    let mut names: Vec<String> = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                print!("{USAGE}");
                return 0;
            }
            // A flag given twice is a usage error, never a silent
            // last-wins — matching `serve`/`router`'s own `--config`
            // guard and `benchmark`'s convention throughout: a
            // scripted invocation that accidentally concatenates two
            // flag sets (e.g. two `--out`s) must not silently export
            // to whichever one happened to land last. A value that
            // itself looks like a flag (`--out --out DIR`, the first
            // `--out` swallowing the second AS ITS PATH) is rejected
            // the same way a missing value is, rather than accepted
            // literally — otherwise the duplicate-flag guard above is
            // trivial to route around, and `DIR` silently becomes a
            // context name instead of the export directory.
            "--out" => match rest.next() {
                Some(path) if out.is_none() && !path.starts_with('-') => {
                    out = Some(PathBuf::from(path));
                }
                Some(_) if out.is_none() => {
                    return crate::config::subcommand_usage_error(
                        "export",
                        "--out needs a directory path",
                    );
                }
                Some(_) => {
                    return crate::config::subcommand_usage_error("export", "--out given twice");
                }
                None => {
                    return crate::config::subcommand_usage_error(
                        "export",
                        "--out needs a directory path",
                    );
                }
            },
            "--config" => match rest.next() {
                Some(path) if config.is_none() && !path.starts_with('-') => {
                    config = Some(PathBuf::from(path));
                }
                Some(_) if config.is_none() => {
                    return crate::config::subcommand_usage_error(
                        "export",
                        "--config needs a file path",
                    );
                }
                Some(_) => {
                    return crate::config::subcommand_usage_error("export", "--config given twice");
                }
                None => {
                    return crate::config::subcommand_usage_error(
                        "export",
                        "--config needs a file path",
                    );
                }
            },
            // Trailing '/' trimmed the same way calibrate/communities
            // already do — a joined path segment must not double up.
            "--url" => match rest.next() {
                Some(value) if url.is_none() && !value.starts_with('-') => {
                    url = Some(value.trim_end_matches('/').to_string());
                }
                Some(_) if url.is_none() => {
                    return crate::config::subcommand_usage_error(
                        "export",
                        "--url needs a server URL",
                    );
                }
                Some(_) => {
                    return crate::config::subcommand_usage_error("export", "--url given twice");
                }
                None => {
                    return crate::config::subcommand_usage_error(
                        "export",
                        "--url needs a server URL",
                    );
                }
            },
            other if other.starts_with('-') => {
                return crate::config::subcommand_usage_error(
                    "export",
                    &format!("unknown flag '{other}'"),
                );
            }
            name => names.push(name.to_string()),
        }
    }
    let Some(out) = out else {
        return crate::config::subcommand_usage_error(
            "export",
            "--out DIR is required (where the streams land)",
        );
    };
    // TAGURU_CONFIG fallback (issue #248 item 2): --config wins, but a
    // deployment file baked in via the environment still applies when
    // it's absent — the same priority serve/health/calibrate/
    // communities/evaluate/restore already give it.
    let config = config.or_else(|| std::env::var_os("TAGURU_CONFIG").map(PathBuf::from));
    // SAFETY (same contract as serve/import): applied while the
    // process is still single-threaded — export never starts a
    // runtime. Loaded before the --url dispatch below, too: a config
    // file is the usual place a deployment's TAGURU_API_TOKEN lives,
    // and Api::new reads the bearer from the environment at
    // construction — the token must already be in place by then.
    if let Some(path) = &config {
        crate::config::load_config(path);
    }

    match url {
        // ADR 0002 §5/§6: `--url` is the only way `export` goes
        // remote — no positional URL argument, no TAGURU_URL or
        // default_base_url() fallback the way `health`/`calibrate`/
        // `communities` have one. Absent, this is exactly the local
        // path that ran before this flag existed (§12.2).
        Some(base) => run_remote(&base, &out, names),
        None => run_local(&out, names),
    }
}

fn run_local(out: &std::path::Path, names: Vec<String>) -> i32 {
    // Registry warnings (WAL replay notes, load errors) must reach the
    // operator; stdout stays reserved for the report lines.
    crate::ingest::init_logging();
    // Export reads; it never embeds, whatever the environment says.
    let state =
        match crate::registry::BootConfig::from_env().boot(None, None, None, None, None, None) {
            Ok(state) => state,
            Err(error) => {
                eprintln!("taguru: export: {error}");
                return 1;
            }
        };

    // Explicit arguments are context IDS, same as the remote path
    // (#964); the enumeration reads both id and display name from the
    // directory rows.
    let explicit = !names.is_empty();
    let mut failures = 0usize;
    let total = if explicit { names.len() } else { 0 };
    let contexts: Vec<(String, String)> = if explicit {
        let mut resolved = Vec::with_capacity(names.len());
        for id in &names {
            match state.directory_entry_by_id(id) {
                Some(entry) => resolved.push((entry.id, entry.name)),
                // A per-item failure, like a failed render — the rest
                // of the subset still exports.
                None => {
                    eprintln!(
                        "taguru: export: context '{id}': no such context (arguments take the \
                         id column of GET /contexts)"
                    );
                    failures += 1;
                }
            }
        }
        resolved
    } else {
        let all: Vec<(String, String)> = state
            .directory()
            .into_iter()
            .map(|entry| (entry.id, entry.name))
            .collect();
        if all.is_empty() {
            eprintln!("taguru: export: the data directory holds no contexts");
            return 1;
        }
        all
    };

    if let Err(error) = fs::create_dir_all(out) {
        eprintln!("taguru: export: cannot create {}: {error}", out.display());
        return 1;
    }

    let exported = export_contexts(
        &contexts,
        out,
        explicit,
        |id| {
            Ok(match id {
                Some(id) if state.context_id_exists(id) => ContextPresence::Exists,
                _ => ContextPresence::Gone,
            })
        },
        |id, name, file_name| export_one(&state, id, name, file_name, out),
    );
    let ExportedContexts {
        file_names,
        failed_ids: failed_context_ids,
        failures: context_failures,
        unsettled_files,
    } = match exported {
        Ok(exported) => exported,
        Err(error) => {
            eprintln!("taguru: export: cannot write {}: {error}", out.display());
            return 1;
        }
    };
    failures += context_failures;
    let total = if explicit { total } else { contexts.len() };

    // Groups ride the FULL export only: a group's truth spans contexts
    // a subset may not carry, and re-importing a partial truth would
    // shrink the group (a restore replaces the record).
    let mut group_count = 0usize;
    let mut group_failures = 0usize;
    let mut stale_failures = unsettled_files;
    if !explicit {
        let (_, all_groups) = state.group_page(None, None, usize::MAX);
        group_count = all_groups.len();
        // Files are named by id (#993 decision 4), so two `groups` that
        // share a name write two files.
        for view in &all_groups {
            let record = StoredGroup {
                id: view.id.clone(),
                name: view.name.clone(),
                description: view.record.description.clone(),
                context_ids: view.record.context_ids.clone(),
                group_ids: view.record.group_ids.clone(),
            };
            match export_group_file(&record, out) {
                Ok(report) => println!("{report}"),
                Err(message) => {
                    eprintln!(
                        "taguru: export: group '{}' ({}): {message}",
                        view.name, view.id
                    );
                    group_failures += 1;
                }
            }
        }
        let expected =
            expected_file_names(&file_names, all_groups.iter().map(|view| view.id.as_str()));
        stale_failures += prune_stale_streams(out, &expected, &failed_context_ids, |_| Ok(true));
    }

    println!(
        "{}",
        summary_line(total - failures, total, group_count, group_failures, 0, out)
    );
    if failures + group_failures + stale_failures > 0 {
        1
    } else {
        0
    }
}

/// The remote twin of [`run_local`]: enumerates a running server's
/// `contexts` and `groups` instead of reading `TAGURU_DATA_DIR`, and
/// fetches each item's stream from its own export endpoint instead of
/// rendering it in-process. Writes land under `out` in the identical
/// layout `run_local` uses, so the two are interchangeable inputs to
/// `taguru import` (ADR 0002 §9).
fn run_remote(base: &str, out: &std::path::Path, names: Vec<String>) -> i32 {
    // ADR 0002 §7: caught before any request leaves the process.
    if let Err(message) = crate::remote::reject_userinfo(base) {
        return crate::config::subcommand_usage_error("export", &message);
    }
    // A base no request could leave on is a usage error (exit 2, issue
    // #751), caught before the snapshot note below prints — `import
    // --url` already refuses it this way, and the two must not answer
    // the same mistake with different shapes.
    if let Err(message) = crate::remote::reject_unusable_base(base) {
        return crate::config::subcommand_usage_error("export", &message);
    }
    let api = Api::new(base.to_string());
    api.warn_on_version_skew("export");
    // ADR 0044's record-format preflight: the server must write the
    // record format this build reads, or nothing is fetched.
    if let Some(message) = api.record_format_refusal("export") {
        eprintln!("{message}");
        return 1;
    }

    // ADR 0002 §9: printed once, before the loop, so it still reaches
    // the operator on a run that fails partway through. stdout stays
    // reserved for report lines, matching run_local's own convention.
    eprintln!(
        "taguru: export: note: each context's stream is internally consistent, but contexts \
         are fetched one request at a time — this is not a point-in-time snapshot across \
         contexts; for one, replicate with TAGURU_REPLICATE_URL and restore it with \
         `taguru restore`"
    );

    // Explicit arguments are context IDS (paths are id-addressed,
    // #964); each resolves to its directory row for the display name
    // the stream and the file carry. The full enumeration gets both
    // from the listing's rows directly.
    let explicit = !names.is_empty();
    let mut failures = 0usize;
    let total = if explicit { names.len() } else { 0 };
    let contexts: Vec<(String, String)> = if explicit {
        let mut resolved = Vec::with_capacity(names.len());
        for id in &names {
            match api.get(&["contexts", id]) {
                Ok(row) => match row["name"].as_str() {
                    Some(name) => resolved.push((id.clone(), name.to_string())),
                    None => {
                        eprintln!("taguru: export: context '{id}': the row carries no name");
                        failures += 1;
                    }
                },
                // A per-item failure, like a failed fetch below — the
                // rest of the subset still exports.
                Err(error) => {
                    eprintln!("taguru: export: context '{id}': {error}");
                    failures += 1;
                }
            }
        }
        resolved
    } else {
        match api.list_context_entries() {
            Ok(rows) if rows.is_empty() => {
                eprintln!("taguru: export: the server at {base} holds no contexts");
                return 1;
            }
            Ok(rows) => rows.into_iter().map(|row| (row.id, row.name)).collect(),
            Err(error) => {
                eprintln!("taguru: export: {error}");
                return 1;
            }
        }
    };

    if let Err(error) = fs::create_dir_all(out) {
        eprintln!("taguru: export: cannot create {}: {error}", out.display());
        return 1;
    }

    let asked: RefCell<BTreeMap<Option<String>, Result<ContextPresence, String>>> =
        RefCell::default();
    let ask_presence = |id: Option<&str>| match id {
        Some(id) if crate::registry::is_context_id(id) => api.context_presence(id),
        _ => api.context_presence(&uuid::Uuid::nil().to_string()),
    };
    let presence = |id: Option<&str>| {
        asked
            .borrow_mut()
            .entry(id.map(str::to_owned))
            .or_insert_with_key(|id| ask_presence(id.as_deref()))
            .clone()
    };
    let exported = export_contexts(&contexts, out, explicit, presence, |id, name, file_name| {
        remote_export_one(&api, id, name, file_name, out)
    });
    let ExportedContexts {
        file_names,
        failed_ids: failed_context_ids,
        failures: context_failures,
        unsettled_files,
    } = match exported {
        Ok(exported) => exported,
        Err(error) => {
            eprintln!("taguru: export: cannot write {}: {error}", out.display());
            return 1;
        }
    };
    failures += context_failures;
    let total = if explicit { total } else { contexts.len() };

    // Same rule as run_local: groups ride the FULL export only.
    let mut group_count = 0usize;
    let mut group_failures = 0usize;
    let mut groups_kept = 0usize;
    let mut stale_failures = unsettled_files;
    if !explicit {
        match api.list_group_rows() {
            Ok(group_rows) => {
                group_count = group_rows.len();
                let listed_ids: BTreeSet<&str> =
                    contexts.iter().map(|(id, _)| id.as_str()).collect();
                let listed_group_ids: BTreeSet<&str> =
                    group_rows.iter().map(|row| row.id.as_str()).collect();
                let member_presence = |id: &str| match listed_ids.contains(id) {
                    true => Ok(ContextPresence::Exists),
                    false => presence(Some(id)),
                };
                for row in &group_rows {
                    let (id, name) = (&row.id, &row.name);
                    match remote_export_group(
                        &api,
                        id,
                        name,
                        out,
                        &listed_group_ids,
                        member_presence,
                    ) {
                        Ok(GroupExport::Written(report)) => println!("{report}"),
                        Ok(GroupExport::Kept(report)) => {
                            println!("{report}");
                            groups_kept += 1;
                        }
                        Err(message) => {
                            eprintln!("taguru: export: group '{name}' ({id}): {message}");
                            group_failures += 1;
                        }
                    }
                }
                let expected =
                    expected_file_names(&file_names, group_rows.iter().map(|row| row.id.as_str()));
                stale_failures +=
                    prune_stale_streams(out, &expected, &failed_context_ids, |context_id| {
                        match context_id {
                            Some(id) if listed_ids.contains(id) => Ok(true),
                            _ => match presence(context_id)? {
                                ContextPresence::Gone => Ok(true),
                                ContextPresence::HiddenByGrant => Ok(false),
                                ContextPresence::Exists => {
                                    Err("its context exists, but the listing left it out"
                                        .to_string())
                                }
                            },
                        }
                    });
            }
            Err(error) => {
                // A full export that cannot even learn its group list
                // is incomplete, whatever the context loop above did —
                // reported the same way any other failure is. No
                // pruning either: without the group list, a stale
                // `.group.jsonl` cannot be told from a live one.
                eprintln!("taguru: export: groups: {error}");
                group_failures += 1;
            }
        }
    }

    println!(
        "{}",
        summary_line(
            total - failures,
            total,
            group_count,
            group_failures,
            groups_kept,
            out
        )
    );
    if failures + group_failures + stale_failures > 0 {
        1
    } else {
        0
    }
}

/// The stream file each exported `context` writes: `{stem}.jsonl` of
/// its display name — the layout every release wrote — except when
/// several exported `contexts` would share that file (names are not
/// unique, issue #961 decision 1, and `out` may ignore letter case):
/// each of those gets `{stem}.{id}.jsonl` instead, so one twin can
/// never silently overwrite the other. [`export_contexts`] also moves a
/// `context` to that name when another one's backup is in the way.
fn context_file_names(
    contexts: &[(String, String)],
    out: &std::path::Path,
) -> std::io::Result<Vec<String>> {
    let case_sensitive = disambiguated_file_names(contexts, str::to_owned);
    let case_insensitive = disambiguated_file_names(contexts, str::to_ascii_lowercase);
    if case_sensitive != case_insensitive && ignores_case(out)? {
        Ok(case_insensitive)
    } else {
        Ok(case_sensitive)
    }
}

fn disambiguated_file_names(
    contexts: &[(String, String)],
    collision_key: fn(&str) -> String,
) -> Vec<String> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (_, name) in contexts {
        *counts.entry(collision_key(name)).or_default() += 1;
    }
    contexts
        .iter()
        .map(|(id, name)| {
            if counts[&collision_key(name)] > 1 {
                file_name_with_id(id, name)
            } else {
                format!("{}.jsonl", crate::registry::file_stem(name))
            }
        })
        .collect()
}

fn file_name_with_id(id: &str, name: &str) -> String {
    format!("{}.{id}.jsonl", crate::registry::file_stem(name))
}

struct ExportedContexts<'a> {
    file_names: Vec<String>,
    failed_ids: BTreeSet<&'a str>,
    failures: usize,
    unsettled_files: usize,
}

/// Exports every one of `contexts` without replacing the only backup of
/// another `context` (#1396): one whose `{stem}.jsonl` holds the stream
/// of a `context` that is neither gone nor exported anew by this run is
/// written to `{stem}.{id}.jsonl`. `is_subset` says that no
/// [`prune_stale_streams`] follows to report and clear what stays.
fn export_contexts<'a>(
    contexts: &'a [(String, String)],
    out: &std::path::Path,
    is_subset: bool,
    presence: impl Fn(Option<&str>) -> Result<ContextPresence, String>,
    export: impl Fn(&str, &str, &str) -> Result<String, String>,
) -> std::io::Result<ExportedContexts<'a>> {
    let mut file_names = context_file_names(contexts, out)?;
    let ids_in_run: BTreeSet<&str> = contexts.iter().map(|(id, _)| id.as_str()).collect();
    let mut written: BTreeSet<&str> = BTreeSet::new();
    let mut failed_ids: BTreeSet<&str> = BTreeSet::new();
    let mut failures = 0usize;
    let mut unsettled_files = 0usize;
    let mut awaiting_occupant: Vec<(usize, String)> = Vec::new();
    let report_kept = |path: &std::path::Path| {
        if is_subset {
            println!(
                "{}: kept — it may be the only backup of another context",
                path.display()
            );
        }
    };

    for (index, (id, name)) in contexts.iter().enumerate() {
        let name_with_id = file_name_with_id(id, name);
        let path = out.join(&file_names[index]);
        let occupant = if file_names[index] == name_with_id {
            Ok(Occupant::None)
        } else {
            occupant_of(&path, id)
        };
        let may_replace = match &occupant {
            Ok(Occupant::None) => true,
            Ok(Occupant::Context(other)) if ids_in_run.contains(other.as_str()) => {
                let has_newer_backup = written.contains(other.as_str());
                if !has_newer_backup {
                    awaiting_occupant.push((index, other.clone()));
                }
                has_newer_backup
            }
            occupant => {
                let occupant_presence = match occupant {
                    Ok(occupant) => presence(occupant.id()),
                    Err(error) => Err(error.to_string()),
                };
                match occupant_presence {
                    Ok(ContextPresence::Gone) => true,
                    Ok(ContextPresence::Exists | ContextPresence::HiddenByGrant) => {
                        report_kept(&path);
                        false
                    }
                    Err(error) => {
                        if is_subset {
                            eprintln!(
                                "taguru: export: cannot tell whether {} is stale, so it stays: \
                                 {error}",
                                path.display()
                            );
                            unsettled_files += 1;
                        }
                        false
                    }
                }
            }
        };
        if !may_replace {
            file_names[index] = name_with_id.clone();
        }
        match export(id, name, &file_names[index]) {
            Ok(report) => {
                println!("{report}");
                written.insert(id);
                if is_subset && file_names[index] != name_with_id {
                    unsettled_files += remove_superseded(&out.join(name_with_id), id, &path);
                }
            }
            Err(message) => {
                eprintln!("taguru: export: context '{name}' ({id}): {message}");
                failed_ids.insert(id);
                failures += 1;
            }
        }
    }

    for (index, occupant) in awaiting_occupant {
        let (id, name) = &contexts[index];
        let path = out.join(format!("{}.jsonl", crate::registry::file_stem(name)));
        if !written.contains(id.as_str()) {
            continue;
        }
        if !written.contains(occupant.as_str()) {
            report_kept(&path);
            continue;
        }
        let path_with_id = out.join(&file_names[index]);
        match crate::storage::commit_staged(&path_with_id, &path) {
            Ok(()) => {
                println!(
                    "{}: renamed from {}",
                    path.display(),
                    path_with_id.display()
                );
                file_names[index] = format!("{}.jsonl", crate::registry::file_stem(name));
            }
            Err(error) => {
                eprintln!(
                    "taguru: export: context '{name}' ({id}): cannot rename {} to {}: {error}",
                    path_with_id.display(),
                    path.display()
                );
                failed_ids.insert(id);
                failures += 1;
            }
        }
    }
    Ok(ExportedContexts {
        file_names,
        failed_ids,
        failures,
        unsettled_files,
    })
}

enum Occupant {
    None,
    Context(String),
    Unidentified,
}

impl Occupant {
    fn id(&self) -> Option<&str> {
        match self {
            Occupant::Context(id) => Some(id),
            Occupant::None | Occupant::Unidentified => None,
        }
    }
}

fn occupant_of(path: &std::path::Path, own_id: &str) -> std::io::Result<Occupant> {
    let Some(header) = stream_header(path)? else {
        return Ok(Occupant::None);
    };
    Ok(match header["context_id"].as_str() {
        Some(id) if id == own_id => Occupant::None,
        Some(id) => Occupant::Context(id.to_string()),
        None => Occupant::Unidentified,
    })
}

fn remove_superseded(older: &std::path::Path, id: &str, newer: &std::path::Path) -> usize {
    let is_backup_of_same_context =
        stream_header(older).map(|header| header.is_some_and(|header| header["context_id"] == id));
    match is_backup_of_same_context.and_then(|is_superseded| {
        if is_superseded {
            crate::storage::remove_persisted_file(older)?;
        }
        Ok(is_superseded)
    }) {
        Ok(false) => 0,
        Ok(true) => {
            println!(
                "{}: removed — {} is the newer backup of the same context",
                older.display(),
                newer.display()
            );
            0
        }
        Err(error) => {
            eprintln!(
                "taguru: export: cannot remove superseded {}: {error}",
                older.display()
            );
            1
        }
    }
}

fn ignores_case(dir: &std::path::Path) -> std::io::Result<bool> {
    let probe = crate::storage::stage_bytes(&dir.join("taguru-case-probe"), b"", false)?;
    let found_in_other_case = match probe.file_name().and_then(std::ffi::OsStr::to_str) {
        Some(name) => dir.join(name.to_ascii_uppercase()).try_exists(),
        None => Err(std::io::ErrorKind::InvalidFilename.into()),
    };
    crate::storage::remove_persisted_file(&probe)?;
    found_in_other_case
}

/// One `context`'s stream, fetched whole from `GET
/// /contexts/{id}/export` and written exactly like the local path
/// writes its own render. A request that outlives `Api`'s 35s budget,
/// or a `context` deleted between enumeration and this fetch, surfaces
/// as an `Err` here and is counted as a per-item failure by the
/// caller — never a reason to abort the rest of the run.
fn remote_export_one(
    api: &Api,
    id: &str,
    name: &str,
    file_name: &str,
    out: &std::path::Path,
) -> Result<String, String> {
    let stream = api.get_raw(&["contexts", id, "export"])?;
    // Validated before it touches disk: write_atomic's whole point is
    // that a crash mid-write must never shred a previously-good
    // backup, which a malformed response would defeat if it landed
    // first and only then failed to parse (see remote_export_group,
    // whose comment this one mirrors). `stream_counts` below is only a
    // best-effort tally for the report line, not a validator — it
    // never errors on malformed input, so real validation has to run
    // through the same parser `taguru import` trusts.
    let parsed = crate::ingest::parse_stream(stream.as_bytes())
        .map_err(|error| format!("context '{name}': not a taguru export stream: {error}"))?;
    // Same wrong-target refusal as remote_export_group's: import applies
    // each batch to its EMBEDDED context id, whatever file it rode in
    // on, so a stream for a different context saved under this name
    // would poison that other context on a later directory import. A
    // context export stream carries only this context's batches (and
    // its own schema record) — never a group record.
    if let Some(other) = parsed
        .batches
        .iter()
        .map(|batch| batch.context_id.as_str())
        .chain(
            parsed
                .schemas
                .iter()
                .map(|(context_id, _)| context_id.as_str()),
        )
        .find(|context_id| *context_id != id)
    {
        return Err(format!(
            "context '{name}': not a taguru export stream: the response carries context \
             '{other}'"
        ));
    }
    if !parsed.groups.is_empty() {
        return Err(format!(
            "context '{name}': not a taguru export stream: the response carries a \
             group record"
        ));
    }
    let path = out.join(file_name);
    crate::storage::write_atomic(&path, stream.as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    let (batches, lines) = stream_counts(&stream);
    Ok(format!(
        "{}: context '{name}' → {batches} source(s), {lines} line(s)",
        path.display()
    ))
}

/// One `group`'s record, fetched from `GET /groups/{id}/export` — the
/// remote twin of [`export_group_file`]. `id` is the directory row's,
/// which the record line must carry; `name` labels the report. An older
/// file that lists a `context` the key's grant hides stays: the fetched
/// record leaves such members out, and importing it would drop them
/// from the `group` (#1396). It loses the members that are confirmed to
/// be deleted and takes over the fetched child `groups`, which no grant
/// filters: a deleted member (#1470) or a nesting older than the other
/// files' (#1473) makes an import into an empty server refuse every
/// `group`.
fn remote_export_group(
    api: &Api,
    id: &str,
    name: &str,
    out: &std::path::Path,
    listed_group_ids: &BTreeSet<&str>,
    member_presence: impl Fn(&str) -> Result<ContextPresence, String>,
) -> Result<GroupExport, String> {
    let stream = api.get_raw(&["groups", id, "export"])?;
    // Validated before it touches disk: write_atomic's whole point is
    // that a crash mid-write must never shred a previously-good
    // backup, which a malformed response would defeat if it landed
    // first and only then failed to parse. Run through the same parser
    // `taguru import` trusts (issue #751) — "parses as JSON" alone
    // would let any well-formed 200 body land as a group file — and
    // required to be exactly one group record, since that is all this
    // endpoint ever streams.
    let parsed = crate::ingest::parse_stream(stream.as_bytes())
        .map_err(|error| format!("group '{name}': not a taguru group record: {error}"))?;
    let record = match (&parsed.batches[..], &parsed.schemas[..], &parsed.groups[..]) {
        ([], [], [record]) if record.id == id => record,
        // A record for a DIFFERENT group written under this id's file
        // would make a later directory import restore the wrong truth —
        // refused like any other wrong shape.
        ([], [], [record]) => {
            return Err(format!(
                "group '{name}': not a taguru group record: the response names group \
                 '{}'",
                record.id
            ));
        }
        _ => {
            return Err(format!(
                "group '{name}': not a taguru group record: the response is not exactly one \
                 group line"
            ));
        }
    };
    let path = out.join(group_file_name(id));
    let older = stream_header(&path)
        .map_err(|error| format!("cannot read {}, so it stays: {error}", path.display()))?
        .unwrap_or(Value::Null);
    let unsettled = |error| {
        format!(
            "cannot tell whether what {} lists still exists, so it stays: {error}",
            path.display()
        )
    };
    if let Some(deleted_contexts) =
        deleted_beside_hidden(listed_ids(&older, "context_ids"), member_presence)
            .map_err(unsettled)?
    {
        if let Some(child) = record
            .group_ids
            .iter()
            .find(|child| !listed_group_ids.contains(child.as_str()))
        {
            return Err(format!(
                "its child group '{child}' exists, but the listing left it out, so {} stays",
                path.display()
            ));
        }
        let mut report = format!(
            "{}: kept — it lists a context this key cannot see, so the record this key gets \
             of group '{name}' may be incomplete",
            path.display()
        );
        let older_groups: BTreeSet<&str> = listed_ids(&older, "group_ids").collect();
        let has_newer_groups = !record.group_ids.iter().eq(older_groups);
        if !deleted_contexts.is_empty() || has_newer_groups {
            update_kept_record(&path, id, &deleted_contexts, &record.group_ids)?;
        }
        if !deleted_contexts.is_empty() {
            let deleted: Vec<&str> = deleted_contexts.into_iter().collect();
            report += &format!(
                "; removed from its members, no longer at the source: {}",
                deleted.join(", ")
            );
        }
        if has_newer_groups {
            let current: Vec<&str> = record.group_ids.iter().map(String::as_str).collect();
            report += &match current.as_slice() {
                [] => "; its child groups were removed, the group has none now".to_string(),
                ids => format!(
                    "; its child groups are now the current ones: {}",
                    ids.join(", ")
                ),
            };
        }
        return Ok(GroupExport::Kept(report));
    }
    crate::storage::write_atomic(&path, stream.as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(GroupExport::Written(format!(
        "{}: group '{name}' → {} member context(s), {} child group(s)",
        path.display(),
        record.context_ids.len(),
        record.group_ids.len()
    )))
}

enum GroupExport {
    Written(String),
    Kept(String),
}

fn listed_ids<'a>(record: &'a Value, field: &str) -> impl Iterator<Item = &'a str> {
    record[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn deleted_beside_hidden<'a>(
    ids: impl Iterator<Item = &'a str>,
    presence: impl Fn(&str) -> Result<ContextPresence, String>,
) -> Result<Option<BTreeSet<&'a str>>, String> {
    let mut any_hidden = false;
    let mut deleted = BTreeSet::new();
    for id in ids {
        match presence(id)? {
            ContextPresence::HiddenByGrant => any_hidden = true,
            ContextPresence::Gone => {
                deleted.insert(id);
            }
            ContextPresence::Exists => {}
        }
    }
    Ok(any_hidden.then_some(deleted))
}

fn update_kept_record(
    path: &std::path::Path,
    group_id: &str,
    deleted_contexts: &BTreeSet<&str>,
    current_groups: &BTreeSet<String>,
) -> Result<(), String> {
    let stays = |reason: String| {
        format!(
            "{} lists deleted contexts or outdated child groups and cannot be updated, so it \
             stays: {reason}",
            path.display()
        )
    };
    let bytes = fs::read(path).map_err(|error| stays(error.to_string()))?;
    let mut older = crate::ingest::parse_stream(bytes.as_slice()).map_err(stays)?;
    let holds_only_groups = older.batches.is_empty() && older.schemas.is_empty();
    let record = match older.groups.as_mut_slice() {
        [record] if holds_only_groups && record.id == group_id => record,
        _ => {
            return Err(stays(format!(
                "it is not exactly the record of group '{group_id}'"
            )));
        }
    };
    record
        .context_ids
        .retain(|id| !deleted_contexts.contains(id.as_str()));
    record.group_ids.clone_from(current_groups);
    crate::storage::write_atomic(path, render_group(record).as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

/// (batches, lines) counted back out of a fetched `context` stream — the
/// counts a remote fetch can honestly claim, since (unlike the local
/// render) there is no in-process [`Rendered`] to report from. A
/// batch is any line whose `type` column is `source`; the key check
/// (rather than a text prefix match) survives field reordering.
fn stream_counts(stream: &str) -> (usize, usize) {
    let mut batches = 0usize;
    let mut lines = 0usize;
    for line in stream.lines() {
        if line.trim().is_empty() {
            continue;
        }
        lines += 1;
        if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(line)
            && object.get("type").and_then(Value::as_str) == Some("source")
        {
            batches += 1;
        }
    }
    (batches, lines)
}

/// The file names a full export claims in `--out`: every `context`'s
/// `{stem}.jsonl` plus every `group`'s `{id}.group.jsonl` — the set
/// [`prune_stale_streams`] preserves. Built from the run's full name
/// lists (attempted, not just succeeded), so a `context` whose fetch
/// failed keeps the file a previous run left under the same name.
fn expected_file_names<'a>(
    context_files: &[String],
    group_ids: impl Iterator<Item = &'a str>,
) -> BTreeSet<String> {
    context_files
        .iter()
        .cloned()
        .chain(group_ids.map(group_file_name))
        .collect()
}

/// The export file of the `group` with `id`: `{id}.group.jsonl` (#993
/// decision 4) — an id never holds a `.`, so it cannot be mistaken for
/// a `context` stream's `{stem}.jsonl` or `{stem}.{id}.jsonl`, and two
/// `groups` that share a name never share a file.
fn group_file_name(id: &str) -> String {
    format!("{id}.group.jsonl")
}

/// A FULL export owns its `--out` directory's stream files: a `context`
/// or `group` deleted since the previous export into the same directory
/// would otherwise leave its old file behind, and a later directory
/// import (`taguru import DIR` expands every `*.jsonl`) would
/// resurrect the deleted entity (issue #751). Removes every `*.jsonl`
/// direct entry of `out` that no name in `expected` opens, reporting each
/// removal as its own stdout line and each entry it could not remove
/// (a directory, a permissions refusal) as a counted failure. Subset
/// exports never call this: they write a slice, not the whole truth.
/// A stream of a `context` in `failed_context_ids` stays under whatever
/// name it has: nothing newer replaced it. So does one `may_remove`
/// refuses: a scoped key's listing omits live `contexts` (#1281). Returns
/// how many entries could not be judged or removed.
fn prune_stale_streams(
    out: &std::path::Path,
    expected: &BTreeSet<String>,
    failed_context_ids: &BTreeSet<&str>,
    may_remove: impl Fn(Option<&str>) -> Result<bool, String>,
) -> usize {
    // Collected upfront so a listing that errors PARTWAY is a failure
    // too — an unlisted stale file silently surviving to exit 0 would
    // defeat the whole point.
    let entries: Vec<fs::DirEntry> =
        match fs::read_dir(out).and_then(|entries| entries.collect::<Result<_, _>>()) {
            Ok(entries) => entries,
            Err(error) => {
                eprintln!("taguru: export: cannot list {}: {error}", out.display());
                return 1;
            }
        };
    let listed: BTreeSet<_> = entries.iter().map(fs::DirEntry::file_name).collect();
    let mut expected_under_other_case: BTreeSet<String> = BTreeSet::new();
    for name in expected {
        if listed.contains(std::ffi::OsStr::new(name)) {
            continue;
        }
        let path = out.join(name);
        match path.symlink_metadata() {
            Ok(_) => {
                expected_under_other_case.insert(name.to_ascii_lowercase());
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidFilename
                ) => {}
            Err(error) => {
                eprintln!("taguru: export: cannot inspect {}: {error}", path.display());
                return 1;
            }
        }
    }
    let mut failures = 0usize;
    for entry in entries {
        let name = entry.file_name();
        // Everything export writes is ASCII (`file_stem` percent-encodes
        // the rest), so a non-UTF-8 name is never ours to touch.
        let Some(name) = name.to_str() else { continue };
        if !name.ends_with(".jsonl")
            || expected.contains(name)
            || expected_under_other_case.contains(&name.to_ascii_lowercase())
        {
            continue;
        }
        // No is_file() pre-filter: an unexpected DIRECTORY named
        // `*.jsonl` makes `remove_file` fail (EISDIR — even for root),
        // and that failure is the honest report: the export cannot
        // converge `out` on the source's truth, and a directory import
        // would trip over the entry too.
        let path = entry.path();
        let header = match stream_header(&path) {
            Ok(header) => header.unwrap_or(Value::Null),
            Err(error) => {
                eprintln!(
                    "taguru: export: cannot tell whether {} is stale, so it stays: {error}",
                    path.display()
                );
                failures += 1;
                continue;
            }
        };
        let context_id = header["context_id"].as_str();
        if context_id.is_some_and(|id| failed_context_ids.contains(id)) {
            continue;
        }
        let is_directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if header["type"] != "group" && !is_directory {
            match may_remove(context_id) {
                Ok(true) => {}
                Ok(false) => {
                    println!(
                        "{}: kept — its context may still exist at the source, where this key \
                         cannot see it",
                        path.display()
                    );
                    continue;
                }
                Err(error) => {
                    eprintln!(
                        "taguru: export: cannot tell whether {} is stale, so it stays: {error}",
                        path.display()
                    );
                    failures += 1;
                    continue;
                }
            }
        }
        match fs::remove_file(&path) {
            Ok(()) => println!(
                "{}: removed — no longer exists at the source",
                path.display()
            ),
            Err(error) => {
                eprintln!(
                    "taguru: export: cannot remove stale {}: {error}",
                    path.display()
                );
                failures += 1;
            }
        }
    }
    failures
}

fn stream_header(path: &std::path::Path) -> std::io::Result<Option<Value>> {
    let is_file = match fs::metadata(path) {
        Ok(metadata) => metadata.is_file(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    if !is_file {
        return Ok(None);
    }
    let mut header = Vec::new();
    std::io::BufReader::new(fs::File::open(path)?).read_until(b'\n', &mut header)?;
    Ok(Some(serde_json::from_slice(&header).unwrap_or(Value::Null)))
}

/// The final report line, identical whether the streams came from the
/// local data directory ([`run_local`]) or a running server
/// ([`run_remote`]) — one summary shape for both.
fn summary_line(
    context_ok: usize,
    context_total: usize,
    group_count: usize,
    group_failures: usize,
    groups_kept: usize,
    out: &std::path::Path,
) -> String {
    format!(
        "export: {context_ok} of {context_total} context(s){} written to {}{}",
        match (group_count, group_failures) {
            (0, 0) => String::new(),
            // `group_count` stays 0 when `list_group_rows()` itself
            // errored — the run still failed (the caller exits
            // non-zero on any `group_failures`), so the summary must
            // say so rather than silently dropping groups as if this
            // were a subset export that never touched them.
            (0, _) => " and groups: enumeration failed".to_string(),
            (count, failures) => format!(
                " and {} of {count} group(s)",
                count - failures - groups_kept
            ),
        },
        out.display(),
        match groups_kept {
            0 => String::new(),
            kept => format!(", {kept} older group file(s) kept"),
        }
    )
}

/// Writes one `group`'s `group` record beside the `context`
/// streams, `{out}/{id}.group.jsonl` ([`group_file_name`]).
fn export_group_file(record: &StoredGroup, out: &std::path::Path) -> Result<String, String> {
    let path = out.join(group_file_name(&record.id));
    crate::storage::write_atomic(&path, render_group(record).as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(format!(
        "{}: group '{}' → {} member context(s), {} child group(s)",
        path.display(),
        record.name,
        record.context_ids.len(),
        record.group_ids.len()
    ))
}

fn export_one(
    state: &AppState,
    id: &str,
    name: &str,
    file_name: &str,
    out: &std::path::Path,
) -> Result<String, String> {
    let snapshot =
        state
            .export_context(id, Deadline::unbounded())
            .map_err(|failure| match failure {
                AccessError::NotFound => "no such context".to_string(),
                AccessError::Load(error) => error,
                AccessError::Unpersisted(error) => error,
                // The CLI runs with Deadline::unbounded(), which never
                // expires — unreachable in practice, kept for
                // exhaustiveness.
                AccessError::DeadlineExceeded => "deadline exceeded".to_string(),
                // Same unreachability: the offline CLI boots with no quota
                // declaration (and an export is a read besides).
                AccessError::QuotaExceeded(error) => error,
            })?;
    let rendered = render(id, &snapshot, Deadline::unbounded())?;
    let path = out.join(file_name);
    // Stage + fsync + rename, never a truncating write in place: a
    // backup that "wrote" but never reached the platter is worse than a
    // refusal, and a crash while REFRESHING an existing backup must not
    // shred the previous good copy — the exact hazard the same helper
    // guards for the server's own images.
    crate::storage::write_atomic(&path, rendered.stream.as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(format!(
        "{}: context '{name}' → {} source(s), {} association line(s), {} alias(es){}{}{}",
        path.display(),
        rendered.batches,
        rendered.association_lines,
        rendered.aliases,
        match rendered.passages {
            0 => String::new(),
            stored => format!(", {stored} passage(s)"),
        },
        match rendered.annotations {
            0 => String::new(),
            annotations => format!(", {annotations} annotation(s)"),
        },
        match rendered.aliases_dropped {
            0 => String::new(),
            dropped => format!(", {dropped} alias(es) dropped (canonical has no live association)"),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use taguru::context::Attribution;

    use crate::ingest;
    use crate::passages::PassageSubmission;
    use crate::registry::AssocOp;

    #[test]
    fn every_usage_variable_is_a_known_key() {
        // This command's own USAGE is invisible to cli.rs's
        // consistency tests: a variable documented here but missing
        // from KNOWN_KEYS would make --config warn "typo?" on a
        // perfectly valid setting.
        crate::config::assert_usage_vars_are_known_keys(USAGE);
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("taguru-export-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// Issue #751's pruning contract at the unit level: everything a
    /// full export names survives, every other `*.jsonl` goes, and a
    /// non-stream file is never touched.
    #[test]
    fn prune_removes_exactly_the_unexpected_stream_files() {
        let dir = scratch_dir("prune");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("keep.jsonl"), b"{}").unwrap();
        fs::write(dir.join("keep.group.jsonl"), b"{}").unwrap();
        fs::write(dir.join("stale.jsonl"), b"{}").unwrap();
        fs::write(dir.join("stale.group.jsonl"), b"{}").unwrap();
        fs::write(dir.join("notes.txt"), b"bystander").unwrap();

        let expected = expected_file_names(&["keep.jsonl".to_string()], std::iter::once("keep"));
        assert_eq!(
            prune_stale_streams(&dir, &expected, &BTreeSet::new(), |_| Ok(true)),
            0
        );

        assert!(dir.join("keep.jsonl").exists());
        assert!(dir.join("keep.group.jsonl").exists());
        assert!(!dir.join("stale.jsonl").exists());
        assert!(!dir.join("stale.group.jsonl").exists());
        assert!(dir.join("notes.txt").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// An unexpected `*.jsonl` entry the prune cannot unlink — forced
    /// with a DIRECTORY, which `remove_file` refuses even for root —
    /// is a counted failure, and each failure is counted exactly once
    /// (two here, alongside one removal that still succeeds).
    #[test]
    fn prune_counts_every_entry_it_cannot_remove() {
        let dir = scratch_dir("prune-fail");
        fs::create_dir_all(dir.join("undead.jsonl")).unwrap();
        fs::write(dir.join("undead.jsonl").join("inner"), b"x").unwrap();
        fs::create_dir_all(dir.join("undead.group.jsonl")).unwrap();
        fs::write(dir.join("stale.jsonl"), b"{}").unwrap();

        let expected = expected_file_names(&[], std::iter::empty::<&str>());
        assert_eq!(
            prune_stale_streams(&dir, &expected, &BTreeSet::new(), |_| Ok(true)),
            2
        );
        assert!(dir.join("undead.jsonl").exists());
        assert!(!dir.join("stale.jsonl").exists());

        // A directory that cannot be listed at all is one failure —
        // an unlisted stale file surviving to exit 0 would defeat the
        // pruning contract.
        assert_eq!(
            prune_stale_streams(
                &dir.join("does-not-exist"),
                &expected,
                &BTreeSet::new(),
                |_| Ok(true)
            ),
            1
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_keeps_a_context_stream_it_may_not_remove() {
        let dir = scratch_dir("prune-may-not-remove");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("hidden.jsonl"), br#"{"context_id": "hidden"}"#).unwrap();
        fs::write(dir.join("unjudged.jsonl"), br#"{"context_id": "unjudged"}"#).unwrap();
        fs::write(dir.join("gone.jsonl"), br#"{"context_id": "gone"}"#).unwrap();
        fs::write(dir.join("unnamed.jsonl"), b"{}").unwrap();
        fs::write(dir.join("gone.group.jsonl"), br#"{"type": "group"}"#).unwrap();
        fs::create_dir(dir.join("undead.jsonl")).unwrap();

        let failures =
            prune_stale_streams(&dir, &BTreeSet::new(), &BTreeSet::new(), |id| match id {
                Some("gone") => Ok(true),
                Some("unjudged") => Err("stub".to_string()),
                _ => Ok(false),
            });

        assert_eq!(failures, 2);
        let left: BTreeSet<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            left,
            [
                "hidden.jsonl",
                "undead.jsonl",
                "unjudged.jsonl",
                "unnamed.jsonl"
            ]
            .map(String::from)
            .into()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Context file names arrive precomputed (`context_file_names`
    /// encodes and — under duplicate display names — disambiguates);
    /// the group half still percent-encodes exactly like the group
    /// writer does, protecting the file the export actually wrote.
    #[test]
    fn expected_file_names_match_the_writers_stem_encoding() {
        let expected = expected_file_names(
            &["%E9%85%92.jsonl".to_string(), "plain.jsonl".to_string()],
            std::iter::once("00000000-0000-4000-9000-000000000001"),
        );
        assert_eq!(
            expected.iter().cloned().collect::<Vec<_>>(),
            vec![
                "%E9%85%92.jsonl".to_string(),
                "00000000-0000-4000-9000-000000000001.group.jsonl".to_string(),
                "plain.jsonl".to_string(),
            ]
        );
    }

    /// The duplicate-name disambiguation rule: a unique display name
    /// keeps its pretty `{stem}.jsonl`; names shared by several
    /// exported contexts each get `{stem}.{id}.jsonl` so one twin can
    /// never overwrite the other.
    #[test]
    fn context_file_names_disambiguate_duplicate_display_names_by_id() {
        let contexts = vec![
            ("id-1".to_string(), "sake".to_string()),
            ("id-2".to_string(), "sake".to_string()),
            ("id-3".to_string(), "plain".to_string()),
        ];
        assert_eq!(
            disambiguated_file_names(&contexts, str::to_owned),
            vec![
                "sake.id-1.jsonl".to_string(),
                "sake.id-2.jsonl".to_string(),
                "plain.jsonl".to_string(),
            ]
        );
    }

    fn filesystem_ignores_case(dir: &std::path::Path) -> bool {
        fs::write(dir.join("lower"), b"").unwrap();
        let ignores_case = fs::read(dir.join("LOWER")).is_ok();
        fs::remove_file(dir.join("lower")).unwrap();
        ignores_case
    }

    #[test]
    fn contexts_differing_only_in_case_never_share_a_file() {
        let dir = scratch_dir("export-case-twins");
        fs::create_dir_all(&dir).unwrap();
        let contexts = vec![
            ("id-1".to_string(), "Live".to_string()),
            ("id-2".to_string(), "live".to_string()),
            ("id-3".to_string(), "Plain".to_string()),
        ];
        let expected = if filesystem_ignores_case(&dir) {
            ["Live.id-1.jsonl", "live.id-2.jsonl", "Plain.jsonl"]
        } else {
            ["Live.jsonl", "live.jsonl", "Plain.jsonl"]
        };

        assert_eq!(context_file_names(&contexts, &dir).unwrap(), expected);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    struct ExportScene {
        dir: PathBuf,
        contexts: Vec<(String, String)>,
        failing: BTreeSet<&'static str>,
        is_subset: bool,
    }

    impl ExportScene {
        fn new(tag: &str, contexts: &[(&str, &str)], backups: &[(&str, &str)]) -> Self {
            let dir = scratch_dir(tag);
            fs::create_dir_all(&dir).unwrap();
            for (file, id) in backups {
                fs::write(dir.join(file), Self::stream(id, "old")).unwrap();
            }
            Self {
                dir,
                contexts: contexts
                    .iter()
                    .map(|(id, name)| (id.to_string(), name.to_string()))
                    .collect(),
                failing: BTreeSet::new(),
                is_subset: false,
            }
        }

        fn stream(id: &str, generation: &str) -> String {
            format!("{{\"context_id\": \"{id}\"}}\n{generation}\n")
        }

        fn export(&self) -> ExportedContexts<'_> {
            export_contexts(
                &self.contexts,
                &self.dir,
                self.is_subset,
                |id| match id {
                    Some("gone") => Ok(ContextPresence::Gone),
                    Some("hidden") => Ok(ContextPresence::HiddenByGrant),
                    Some("alive") => Ok(ContextPresence::Exists),
                    _ => Err("stub".to_string()),
                },
                |id, _, file_name| {
                    if self.failing.contains(id) {
                        return Err("stub".to_string());
                    }
                    fs::write(self.dir.join(file_name), Self::stream(id, "new")).unwrap();
                    Ok(String::new())
                },
            )
            .unwrap()
        }

        fn files(&self) -> BTreeMap<String, String> {
            fs::read_dir(&self.dir)
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    let stream = fs::read_to_string(entry.path()).unwrap();
                    let (header, generation) = stream.split_once('\n').unwrap();
                    let header: Value = serde_json::from_str(header).unwrap();
                    (
                        entry.file_name().into_string().unwrap(),
                        format!(
                            "{} {}",
                            generation.trim_end(),
                            header["context_id"].as_str().unwrap_or("unidentified")
                        ),
                    )
                })
                .collect()
        }
    }

    impl Drop for ExportScene {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn files(expected: &[(&str, &str)]) -> BTreeMap<String, String> {
        expected
            .iter()
            .map(|(file, content)| (file.to_string(), content.to_string()))
            .collect()
    }

    #[test]
    fn a_context_never_replaces_the_backup_of_one_that_is_not_gone() {
        for (occupant, unsettled_in_a_subset) in [("hidden", 0), ("alive", 0), ("unjudged", 1)] {
            for is_subset in [true, false] {
                let mut scene = ExportScene::new(
                    "occupant-stays",
                    &[("id-1", "sake")],
                    &[("sake.jsonl", occupant)],
                );
                scene.is_subset = is_subset;

                let exported = scene.export();

                assert_eq!(exported.file_names, ["sake.id-1.jsonl"]);
                assert_eq!(exported.failures, 0);
                assert_eq!(
                    exported.unsettled_files,
                    if is_subset { unsettled_in_a_subset } else { 0 }
                );
                assert_eq!(
                    scene.files(),
                    files(&[
                        ("sake.id-1.jsonl", "new id-1"),
                        ("sake.jsonl", &format!("old {occupant}")),
                    ])
                );
            }
        }
    }

    #[test]
    fn a_context_replaces_its_own_backup_and_that_of_one_that_is_gone() {
        for occupant in ["id-1", "gone"] {
            let mut scene = ExportScene::new(
                "occupant-goes",
                &[("id-1", "sake")],
                &[("sake.jsonl", occupant)],
            );
            scene.is_subset = true;

            let exported = scene.export();

            assert_eq!(exported.file_names, ["sake.jsonl"]);
            assert_eq!((exported.failures, exported.unsettled_files), (0, 0));
            assert_eq!(scene.files(), files(&[("sake.jsonl", "new id-1")]));
        }
    }

    #[test]
    fn a_subset_that_takes_over_a_file_leaves_no_second_backup_of_the_context() {
        let backups = [("sake.jsonl", "gone"), ("sake.id-1.jsonl", "id-1")];
        let mut scene = ExportScene::new("superseded", &[("id-1", "sake")], &backups);
        scene.is_subset = true;
        scene.failing = ["id-1"].into();
        assert_eq!(scene.export().failures, 1);
        assert_eq!(
            scene.files(),
            files(&[("sake.id-1.jsonl", "old id-1"), ("sake.jsonl", "old gone")])
        );

        scene.failing.clear();
        assert_eq!(scene.export().unsettled_files, 0);
        assert_eq!(scene.files(), files(&[("sake.jsonl", "new id-1")]));

        let foreign = [("sake.jsonl", "gone"), ("sake.id-1.jsonl", "alive")];
        let mut scene = ExportScene::new("superseded-foreign", &[("id-1", "sake")], &foreign);
        scene.is_subset = true;
        assert_eq!(scene.export().unsettled_files, 0);
        assert_eq!(
            scene.files(),
            files(&[("sake.id-1.jsonl", "old alive"), ("sake.jsonl", "new id-1")])
        );
    }

    #[test]
    fn a_subset_retry_clears_the_second_backup_an_interrupted_run_left() {
        let backups = [("sake.jsonl", "id-1"), ("sake.id-1.jsonl", "id-1")];
        let mut scene = ExportScene::new("superseded-retry", &[("id-1", "sake")], &backups);
        scene.is_subset = true;

        assert_eq!(scene.export().unsettled_files, 0);

        assert_eq!(scene.files(), files(&[("sake.jsonl", "new id-1")]));
    }

    #[cfg(unix)]
    #[test]
    fn a_backup_that_cannot_be_read_is_neither_replaced_nor_pruned() {
        use std::os::unix::fs::PermissionsExt;
        let mut scene = ExportScene::new(
            "occupant-unreadable",
            &[("id-1", "sake")],
            &[("sake.jsonl", "gone")],
        );
        let sake = scene.dir.join("sake.jsonl");
        fs::set_permissions(&sake, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&sake).is_ok() {
            return;
        }

        scene.is_subset = true;
        let exported = scene.export();
        assert_eq!(exported.file_names, ["sake.id-1.jsonl"]);
        assert_eq!(exported.unsettled_files, 1);
        let expected = exported.file_names.iter().cloned().collect();
        assert_eq!(
            prune_stale_streams(&scene.dir, &expected, &BTreeSet::new(), |_| Ok(true)),
            1
        );

        fs::set_permissions(&sake, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            scene.files(),
            files(&[("sake.id-1.jsonl", "new id-1"), ("sake.jsonl", "old gone")])
        );
    }

    #[test]
    fn a_file_changes_hands_once_its_former_context_has_a_newer_backup() {
        let contexts = [("id-1", "sake"), ("id-2", "wine")];
        for backups in [
            [("sake.jsonl", "id-2"), ("wine.jsonl", "gone")],
            [("sake.jsonl", "id-1"), ("wine.jsonl", "id-1")],
            [("sake.jsonl", "id-2"), ("wine.jsonl", "id-1")],
        ] {
            let scene = ExportScene::new("handover", &contexts, &backups);

            let exported = scene.export();

            assert_eq!(exported.file_names, ["sake.jsonl", "wine.jsonl"]);
            assert_eq!(exported.failures, 0);
            assert_eq!(
                scene.files(),
                files(&[("sake.jsonl", "new id-1"), ("wine.jsonl", "new id-2")])
            );
        }
    }

    #[test]
    fn a_failed_context_keeps_its_backup_under_a_name_another_context_took() {
        for contexts in [
            [("id-1", "sake"), ("id-2", "wine")],
            [("id-2", "wine"), ("id-1", "sake")],
        ] {
            let mut scene =
                ExportScene::new("handover-failed", &contexts, &[("sake.jsonl", "id-2")]);
            scene.failing = ["id-2"].into();

            let exported = scene.export();

            assert_eq!(exported.failed_ids, ["id-2"].into());
            assert_eq!(exported.failures, 1);
            assert_eq!(
                scene.files(),
                files(&[("sake.id-1.jsonl", "new id-1"), ("sake.jsonl", "old id-2")])
            );
        }
    }

    #[test]
    fn a_rename_that_fails_is_a_failure_that_protects_the_context_from_pruning() {
        let contexts = [("id-1", "sake"), ("id-2", "wine")];
        let scene = ExportScene::new("handover-rename", &contexts, &[("sake.jsonl", "id-2")]);
        crate::storage::fail_persistence_ops_after(0);

        let exported = scene.export();

        assert!(!crate::storage::clear_persistence_fault());
        assert_eq!(exported.failed_ids, ["id-1"].into());
        assert_eq!(exported.failures, 1);
        assert_eq!(scene.files()["sake.id-1.jsonl"], "new id-1");
    }

    #[test]
    fn deleted_members_count_only_beside_a_hidden_one_and_with_every_answer() {
        let deleted = |ids: &[&'static str]| {
            super::deleted_beside_hidden(ids.iter().copied(), |id| match id {
                "hidden" => Ok(ContextPresence::HiddenByGrant),
                "gone" => Ok(ContextPresence::Gone),
                "alive" => Ok(ContextPresence::Exists),
                _ => Err("stub".to_string()),
            })
        };
        assert_eq!(deleted(&["gone", "alive"]), Ok(None));
        assert_eq!(deleted(&["alive", "hidden"]), Ok(Some(BTreeSet::new())));
        assert_eq!(
            deleted(&["hidden", "gone", "alive"]),
            Ok(Some(BTreeSet::from(["gone"])))
        );
        assert!(deleted(&["hidden", "unjudged"]).is_err());
        assert!(deleted(&["unjudged", "gone"]).is_err());
    }

    #[test]
    fn prune_keeps_a_failed_contexts_previous_stream_under_any_name() {
        let dir = scratch_dir("export-prune-failed");
        fs::create_dir_all(&dir).unwrap();
        for (file, id) in [("live.jsonl", "id-1"), ("gone.jsonl", "id-2")] {
            let header = format!("{{\"type\": \"source\", \"context_id\": \"{id}\"}}\n{{}}\n");
            fs::write(dir.join(file), header).unwrap();
        }
        let expected: BTreeSet<String> = ["live.id-1.jsonl".to_string()].into();

        assert_eq!(
            prune_stale_streams(&dir, &expected, &["id-1"].into(), |_| Ok(true)),
            0
        );
        assert!(dir.join("live.jsonl").exists());
        assert!(!dir.join("gone.jsonl").exists());

        assert_eq!(
            prune_stale_streams(&dir, &expected, &BTreeSet::new(), |_| Ok(true)),
            0
        );
        assert!(!dir.join("live.jsonl").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_removes_nothing_unless_every_expected_name_can_be_looked_up() {
        let dir = scratch_dir("export-prune-uninspectable");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("live.jsonl"), b"{}").unwrap();
        let below_a_file: BTreeSet<String> = ["live.jsonl/x.jsonl".to_string()].into();
        assert_eq!(
            prune_stale_streams(&dir, &below_a_file, &BTreeSet::new(), |_| Ok(true)),
            1
        );
        assert!(dir.join("live.jsonl").exists());

        let too_long: BTreeSet<String> = [format!("{}.jsonl", "x".repeat(300))].into();
        assert_eq!(
            prune_stale_streams(&dir, &too_long, &BTreeSet::new(), |_| Ok(true)),
            0
        );
        assert!(!dir.join("live.jsonl").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_keeps_the_expected_file_listed_under_another_case() {
        let dir = scratch_dir("export-prune-case");
        fs::create_dir_all(&dir).unwrap();
        let expected: BTreeSet<String> = ["Live.jsonl".to_string()].into();

        fs::write(dir.join("live.jsonl"), b"previous").unwrap();
        assert_eq!(
            prune_stale_streams(&dir, &expected, &BTreeSet::new(), |_| Ok(true)),
            0
        );
        assert_eq!(
            dir.join("live.jsonl").exists(),
            filesystem_ignores_case(&dir)
        );

        fs::write(dir.join("live.jsonl"), b"previous").unwrap();
        crate::storage::write_atomic(&dir.join("Live.jsonl"), b"current").unwrap();
        fs::write(dir.join("gone.jsonl"), b"stale").unwrap();
        assert_eq!(
            prune_stale_streams(&dir, &expected, &BTreeSet::new(), |_| Ok(true)),
            0
        );
        assert_eq!(fs::read(dir.join("Live.jsonl")).unwrap(), b"current");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    fn op(
        subject: &str,
        label: &str,
        object: &str,
        weight: f64,
        source: Option<&str>,
        paragraph: Option<u32>,
    ) -> AssocOp {
        AssocOp {
            subject: subject.to_string(),
            label: label.to_string(),
            object: object.to_string(),
            weight,
            source: source.map(String::from),
            paragraph,
        }
    }

    /// One edge reduced to what must survive the round trip: the real
    /// (non-reserved) attributions, and the sourceless share — which A
    /// holds as arithmetic residual and B holds as an attribution to
    /// the reserved id. Weights are exact here because the fixture
    /// uses exactly representable values.
    #[derive(Debug, PartialEq, PartialOrd)]
    struct Reduced {
        subject: String,
        label: String,
        object: String,
        count: u64,
        real: Vec<(String, f64, u64, Option<u32>)>,
        unsourced_sum: f64,
        unsourced_count: u64,
    }

    fn reduce(associations: &[Association]) -> Vec<Reduced> {
        let mut reduced: Vec<Reduced> = associations
            .iter()
            .filter(|association| association.count > 0)
            .map(|association| {
                let mut real: Vec<(String, f64, u64, Option<u32>)> = Vec::new();
                let mut unsourced_sum = 0.0;
                let mut unsourced_count = 0;
                let mut attributed_sum = 0.0;
                let mut attributed_count = 0;
                for attribution in &association.attributions {
                    attributed_sum += attribution.weight;
                    attributed_count += attribution.count;
                    if attribution.source == UNSOURCED_SOURCE {
                        unsourced_sum += attribution.weight;
                        unsourced_count += attribution.count;
                    } else {
                        real.push((
                            attribution.source.clone(),
                            attribution.weight,
                            attribution.count,
                            attribution.paragraph,
                        ));
                    }
                }
                // Whatever the totals say beyond the attributions is
                // A-side sourceless weight; fold it in with B's
                // reserved attribution so both sides reduce alike.
                unsourced_sum += association.weight * association.count as f64 - attributed_sum;
                unsourced_count += association.count - attributed_count;
                real.sort_by(|a, b| a.partial_cmp(b).unwrap());
                Reduced {
                    subject: association.subject.clone(),
                    label: association.label.clone(),
                    object: association.object.clone(),
                    count: association.count,
                    real,
                    unsourced_sum,
                    unsourced_count,
                }
            })
            .collect();
        reduced.sort_by(|a, b| a.partial_cmp(b).unwrap());
        reduced
    }

    #[test]
    fn a_context_round_trips_through_export_and_import() {
        let state_a =
            crate::registry::AppState::boot(scratch_dir("roundtrip-a"), usize::MAX, None).unwrap();
        state_a
            .create(
                "sake",
                ContextMeta {
                    description: "酒蔵の知識".to_string(),
                    pinned: true,
                    dice_floor: Some(0.25),
                    semantic_floor: Some(0.5),
                },
            )
            .map_err(|_| "create")
            .unwrap();
        state_a
            .add_associations(
                &state_a.id_of("sake"),
                vec![
                    // Corroborated twice by a.md — the locator rides the
                    // first assertion — and once more by b.md.
                    op("青嶺酒造", "代表銘柄", "青嶺", 1.0, Some("a.md"), Some(0)),
                    op("青嶺酒造", "代表銘柄", "青嶺", 1.0, Some("a.md"), None),
                    op("青嶺酒造", "代表銘柄", "青嶺", 2.5, Some("b.md"), Some(1)),
                    // Sourceless weight — the reserved-batch case.
                    op("青嶺酒造", "杜氏", "高瀬", 1.5, None, None),
                    // Will be fully retracted: must shed on export.
                    op("青嶺酒造", "廃止銘柄", "旧銘", 1.0, Some("gone.md"), None),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state_a
            .store_passages(
                &state_a.id_of("sake"),
                BTreeMap::from([
                    (
                        "a.md".to_string(),
                        PassageSubmission {
                            text: "青嶺酒造は1907年創業。\n\n代表銘柄は青嶺。".to_string(),
                            questions: vec![(0, "いつ創業した?".to_string())],
                            sections: vec![(0, "沿革".to_string())],
                            // A locator (ADR 0007 §7) rides beside the
                            // section: the round trip below must
                            // preserve both independently.
                            locators: vec![(
                                0,
                                crate::passages::Locator {
                                    kind: "page".to_string(),
                                    value: "12".to_string(),
                                },
                            )],
                            // Populated metadata (#167): the round trip
                            // below must preserve it — stored_at
                            // included, or a backup would silently
                            // re-date every source to its restore time.
                            meta: crate::passages::SourceMeta {
                                stored_at: Some(1_700_000_000),
                                date: Some(1_181_600_000),
                                tags: vec!["蔵".to_string(), "酒".to_string()],
                            },
                        },
                    ),
                    (
                        "b.md".to_string(),
                        PassageSubmission {
                            text: "杜氏の紹介。\n\n代表銘柄の解説。".to_string(),
                            questions: Vec::new(),
                            sections: Vec::new(),
                            locators: Vec::new(),
                            meta: crate::passages::SourceMeta::default(),
                        },
                    ),
                ]),
            )
            .unwrap()
            .unwrap();
        state_a
            .add_aliases(
                &state_a.id_of("sake"),
                &BTreeMap::from([
                    ("Aomine".to_string(), "青嶺酒造".to_string()),
                    // Canonical loses its every edge below: must drop.
                    ("Kyumei".to_string(), "旧銘".to_string()),
                ]),
                &BTreeMap::from([("とじ".to_string(), "杜氏".to_string())]),
            )
            .unwrap()
            .unwrap();
        state_a
            .retract_source(&state_a.id_of("sake"), "gone.md")
            .unwrap();

        let snapshot_a = state_a
            .export_context(&state_a.id_of("sake"), Deadline::unbounded())
            .unwrap();
        let rendered = render(&state_a.id_of("sake"), &snapshot_a, Deadline::unbounded()).unwrap();
        assert_eq!(rendered.aliases_dropped, 1, "the edgeless canonical");

        // Restore into a fresh directory, twice — the second pass
        // proves the stream is idempotent (retract-then-apply).
        let state_b =
            crate::registry::AppState::boot(scratch_dir("roundtrip-b"), usize::MAX, None).unwrap();
        for _ in 0..2 {
            let stream = ingest::parse_stream(rendered.stream.as_bytes()).unwrap();
            assert_eq!(
                stream.batches.len(),
                3,
                "a.md, b.md, and the reserved batch"
            );
            for batch in &stream.batches {
                ingest::apply_batch(&state_b, batch, Deadline::unbounded())
                    .map_err(|r| r.text())
                    .unwrap();
            }
        }
        let snapshot_b = state_b
            .export_context(&state_b.id_of("sake"), Deadline::unbounded())
            .unwrap();

        // The restored context has a REAL attribution to the reserved
        // "export:unsourced" id now (import stamped it from the batch
        // header). Re-rendering must NOT refuse — it folds back into a
        // sourceless batch — so the backup stream is a true fixed point.
        let rendered_b = render(&state_b.id_of("sake"), &snapshot_b, Deadline::unbounded())
            .expect("re-export must not refuse");
        let rendered_c = {
            let state_c =
                crate::registry::AppState::boot(scratch_dir("roundtrip-c"), usize::MAX, None)
                    .unwrap();
            for batch in ingest::parse_stream(rendered_b.stream.as_bytes())
                .unwrap()
                .batches
            {
                ingest::apply_batch(&state_c, &batch, Deadline::unbounded())
                    .map_err(|r| r.text())
                    .unwrap();
            }
            render(
                &state_c.id_of("sake"),
                &state_c
                    .export_context(&state_c.id_of("sake"), Deadline::unbounded())
                    .unwrap(),
                Deadline::unbounded(),
            )
            .unwrap()
        };
        assert_eq!(
            rendered_b.stream, rendered_c.stream,
            "export must be a fixed point across a second round trip"
        );

        assert_eq!(snapshot_b.meta.description, "酒蔵の知識");
        assert!(snapshot_b.meta.pinned);
        assert_eq!(snapshot_b.meta.dice_floor, Some(0.25));
        assert_eq!(snapshot_b.meta.semantic_floor, Some(0.5));
        assert_eq!(
            reduce(&snapshot_a.associations),
            reduce(&snapshot_b.associations),
            "live graph content must survive the trip"
        );
        assert!(
            snapshot_b.associations.len() < snapshot_a.associations.len(),
            "the fully retracted edge must shed (export doubles as compaction)"
        );
        let aliases_b: Vec<_> = snapshot_b.concept_aliases.clone();
        assert_eq!(
            aliases_b,
            vec![("Aomine".to_string(), "青嶺酒造".to_string())]
        );
        assert_eq!(
            snapshot_b.label_aliases,
            vec![("とじ".to_string(), "杜氏".to_string())]
        );
        type StoredPassage = (
            String,
            Vec<(u32, String)>,
            Vec<(u32, String)>,
            Vec<(u32, crate::passages::Locator)>,
        );
        let passages_b: BTreeMap<String, StoredPassage> = snapshot_b
            .passages
            .iter()
            .map(|(source, record)| {
                (
                    source.clone(),
                    (
                        record.text.to_string(),
                        record.questions.clone(),
                        record.sections.clone(),
                        record.locators.clone(),
                    ),
                )
            })
            .collect();
        assert_eq!(passages_b.len(), 2);
        assert_eq!(
            passages_b["a.md"],
            (
                "青嶺酒造は1907年創業。\n\n代表銘柄は青嶺。".to_string(),
                vec![(0, "いつ創業した?".to_string())],
                vec![(0, "沿革".to_string())],
                vec![(
                    0,
                    crate::passages::Locator {
                        kind: "page".to_string(),
                        value: "12".to_string(),
                    },
                )],
            )
        );
        assert_eq!(passages_b["b.md"].1, Vec::new());
        // The metadata trio (#167) survives the trip intact —
        // stored_at especially: import must preserve the ORIGINAL
        // stamp, not re-date the source to its restore time.
        let meta = |snapshot: &ExportSnapshot, source: &str| {
            snapshot
                .passages
                .iter()
                .find(|(name, _)| name == source)
                .map(|(_, record)| record.meta.clone())
                .unwrap()
        };
        assert_eq!(
            meta(&snapshot_b, "a.md"),
            crate::passages::SourceMeta {
                stored_at: Some(1_700_000_000),
                date: Some(1_181_600_000),
                tags: vec!["蔵".to_string(), "酒".to_string()],
            }
        );
        assert_eq!(
            meta(&snapshot_b, "b.md").stored_at,
            meta(&snapshot_a, "b.md").stored_at,
            "a store-stamped source keeps its stamp through the trip"
        );
    }

    fn apply_stream(state: &AppState, stream: &str) -> usize {
        ingest::parse_stream(stream.as_bytes())
            .unwrap()
            .batches
            .iter()
            .map(|batch| {
                ingest::apply_batch(state, batch, Deadline::unbounded())
                    .map_err(|refusal| refusal.text())
                    .unwrap()
                    .annotations_stored
            })
            .sum()
    }

    fn exported(state: &AppState, id: &str) -> Rendered {
        render(
            id,
            &state.export_context(id, Deadline::unbounded()).unwrap(),
            Deadline::unbounded(),
        )
        .unwrap()
    }

    fn note_views(state: &AppState, id: &str) -> Vec<(String, Option<u32>, bool)> {
        state
            .annotations(id, "a.md")
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|view| (view.annotation.body, view.annotation.paragraph, view.stale))
            .collect()
    }

    /// ADR 0068: every annotation rides
    /// its source's batch whole, so a restore reproduces it — a stale
    /// note stays stale — and a repeat import adds only the ids the
    /// `context` does not hold.
    #[test]
    fn annotations_round_trip_whole_and_a_restore_adds_only_missing_ids() {
        let state_a = AppState::boot(scratch_dir("annotations-a"), usize::MAX, None).unwrap();
        state_a
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let id = state_a.id_of("sake");
        let header = format!("{{\"type\":\"source\",\"id\":\"a.md\",\"context_id\":\"{id}\"}}");
        apply_stream(
            &state_a,
            &format!("{header}\n{{\"passage\":\"壱。\\n\\n弐。\"}}\n"),
        );
        for (paragraph, body, author) in [
            (Some(0), "first paragraph", Some("ci")),
            (None, "whole source", None),
            (Some(1), "goes stale", Some("ci")),
        ] {
            state_a
                .annotate(
                    &id,
                    "a.md",
                    paragraph,
                    body.to_string(),
                    author.map(str::to_string),
                )
                .unwrap()
                .unwrap();
        }
        apply_stream(
            &state_a,
            &format!("{header}\n{{\"passage\":\"壱。\\n\\n改。\"}}\n"),
        );
        let expected = vec![
            ("first paragraph".to_string(), Some(0), false),
            ("whole source".to_string(), None, true),
            ("goes stale".to_string(), Some(1), true),
        ];
        assert_eq!(note_views(&state_a, &id), expected);

        let rendered = exported(&state_a, &id);
        assert_eq!(rendered.annotations, 3);
        let stream = rendered.stream;
        let lines: Vec<Value> = stream
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[1]["passage"], "壱。\n\n改。");
        let notes: Vec<&Value> = lines
            .iter()
            .filter(|line| line.get("annotation").is_some())
            .collect();
        assert_eq!(notes.len(), 3, "{stream}");
        assert_eq!(notes[0]["author"], "ci");
        assert_eq!(notes[0]["paragraph"], 0);
        assert!(notes[1].get("author").is_none() && notes[1].get("paragraph").is_none());
        assert_eq!(
            notes[0]["text_sha256"],
            crate::sha256::sha256_hex("壱。".as_bytes())
        );

        let state_b = AppState::boot(scratch_dir("annotations-b"), usize::MAX, None).unwrap();
        assert_eq!(apply_stream(&state_b, &stream), 3);
        assert_eq!(
            note_views(&state_b, &id),
            expected,
            "a stale note stays stale"
        );
        assert_eq!(
            exported(&state_b, &id).stream,
            stream,
            "the stream is a fixed point"
        );

        assert_eq!(apply_stream(&state_b, &stream), 0, "a repeat adds nothing");
        state_b
            .annotate(&id, "a.md", None, "local".to_string(), None)
            .unwrap()
            .unwrap();
        let first_id = state_b.annotations(&id, "a.md").unwrap().unwrap()[0]
            .annotation
            .id
            .clone();
        state_b.delete_annotation(&id, &first_id).unwrap().unwrap();
        assert_eq!(
            apply_stream(&state_b, &stream),
            1,
            "the deleted note comes back"
        );
        let bodies: Vec<String> = note_views(&state_b, &id)
            .into_iter()
            .map(|(body, _, _)| body)
            .collect();
        assert_eq!(
            bodies,
            ["whole source", "goes stale", "local", "first paragraph"],
            "a standing note survives, and a restored one lands last"
        );
    }

    /// #1221: a re-import whose passage store is refused (here the
    /// passage-log backstop) must not strand the source's annotations
    /// on no passage, where the export would leave them out.
    #[test]
    fn a_refused_reimport_keeps_the_old_passage_and_its_annotations_exportable() {
        let dir = scratch_dir("refused-reimport");
        let id = {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            let id = state.id_of("sake");
            let header = format!("{{\"type\":\"source\",\"id\":\"a.md\",\"context_id\":\"{id}\"}}");
            apply_stream(&state, &format!("{header}\n{{\"passage\":\"壱。\"}}\n"));
            state
                .annotate(&id, "a.md", None, "keep me".to_string(), None)
                .unwrap()
                .unwrap();
            id
        };
        let header = format!("{{\"type\":\"source\",\"id\":\"a.md\",\"context_id\":\"{id}\"}}");
        let reimport = format!("{header}\n{{\"passage\":\"改。\"}}\n");
        {
            let state = AppState::boot_with(
                dir.clone(),
                usize::MAX,
                None,
                crate::registry::BootOptions {
                    passages_wal_max_bytes: 1,
                    auto_compact: None,
                    ..crate::registry::BootOptions::default()
                },
            )
            .unwrap();
            let parsed = ingest::parse_stream(reimport.as_bytes()).unwrap();
            assert_eq!(note_views(&state, &id).len(), 1);
            let blocked_snapshot = dir.join(format!("{id}.passages.bin"));
            std::fs::create_dir(&blocked_snapshot).unwrap();
            assert!(
                ingest::apply_batch(&state, &parsed.batches[0], Deadline::unbounded()).is_err(),
                "the backstop refuses the passage store"
            );
            std::fs::remove_dir(&blocked_snapshot).unwrap();
            assert_eq!(
                note_views(&state, &id),
                vec![("keep me".to_string(), None, false)]
            );
            let rendered = exported(&state, &id);
            assert_eq!(rendered.annotations, 1);
            let lines: Vec<Value> = rendered
                .stream
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(lines[1]["passage"], "壱。");
        }

        let state = AppState::boot(dir, usize::MAX, None).unwrap();
        apply_stream(&state, &reimport);
        assert_eq!(
            note_views(&state, &id),
            vec![("keep me".to_string(), None, true)],
            "the retry lands the new passage under the kept note"
        );
        assert_eq!(exported(&state, &id).annotations, 1);
    }

    #[test]
    fn filtering_to_sources_keeps_only_their_annotations() {
        let note = |id: &str| Annotation {
            id: id.to_string(),
            paragraph: None,
            body: "note".to_string(),
            text_sha256: "0".repeat(64),
            created_at: 1,
            author: None,
        };
        let mut snap = snapshot(Vec::new());
        snap.annotations = BTreeMap::from([
            ("keep.md".to_string(), vec![note("k")]),
            ("drop.md".to_string(), vec![note("d")]),
        ]);
        let filtered = filter_to_sources(snap, &BTreeSet::from(["keep.md".to_string()]));
        assert_eq!(
            filtered.annotations,
            BTreeMap::from([("keep.md".to_string(), vec![note("k")])])
        );
    }

    fn snapshot(associations: Vec<Association>) -> ExportSnapshot {
        ExportSnapshot {
            name: "テスト".to_string(),
            meta: ContextMeta {
                description: "テスト".to_string(),
                pinned: false,
                dice_floor: None,
                semantic_floor: None,
            },
            associations,
            concept_aliases: Vec::new(),
            label_aliases: Vec::new(),
            passages: Vec::new(),
            annotations: BTreeMap::new(),
            schema: None,
        }
    }

    fn association(count: u64, attributions: Vec<Attribution>) -> Association {
        // weight is the average; reconstruct it from the parts the way
        // the library exposes it.
        let sum: f64 = attributions.iter().map(|a| a.weight).sum();
        Association {
            subject: "青嶺酒造".to_string(),
            label: "杜氏".to_string(),
            object: "高瀬".to_string(),
            weight: if count == 0 { 0.0 } else { sum / count as f64 },
            count,
            attributions,
        }
    }

    #[test]
    fn corroboration_re_renders_as_count_lines() {
        let mut snapshot = snapshot(vec![association(
            3,
            vec![Attribution {
                source: "a.md".to_string(),
                weight: 6.0,
                count: 3,
                paragraph: Some(0),
            }],
        )]);
        snapshot.passages = vec![("a.md".to_string(), PassageRecord::for_tests("甲"))];
        let rendered = render("sake", &snapshot, Deadline::unbounded()).unwrap();
        assert_eq!(rendered.batches, 1);
        assert_eq!(rendered.association_lines, 3);
        let lines: Vec<&str> = rendered.stream.lines().collect();
        assert_eq!(lines.len(), 5, "header + passage + three assertions");
        // The locator rides the first assertion only.
        assert!(lines[2].contains("\"paragraph\":0"));
        assert!(!lines[3].contains("paragraph"));
        assert!(lines[2].contains("\"weight\":2.0"));
    }

    /// A locator whose source never stored a passage points at nothing,
    /// and import refuses a paragraph in a passage-less batch: export
    /// drops it, so the stream restores.
    #[test]
    fn a_locator_without_a_stored_passage_is_dropped_so_the_stream_restores() {
        let rendered = render(
            "017a80b6-80ac-4531-b4ca-a82c4659f007",
            &snapshot(vec![association(
                1,
                vec![Attribution {
                    source: "a.md".to_string(),
                    weight: 1.0,
                    count: 1,
                    paragraph: Some(2),
                }],
            )]),
            Deadline::unbounded(),
        )
        .unwrap();
        assert!(
            !rendered.stream.contains("paragraph"),
            "{}",
            rendered.stream
        );
        crate::ingest::parse_batch(std::io::Cursor::new(rendered.stream.as_bytes()))
            .unwrap_or_else(|error| panic!("{error}\n{}", rendered.stream));
    }

    #[test]
    fn unsourced_weight_lands_in_the_reserved_batch() {
        // count 3, but only 2 assertions attributed: one came sourceless.
        let mut edge = association(
            3,
            vec![Attribution {
                source: "a.md".to_string(),
                weight: 2.0,
                count: 2,
                paragraph: None,
            }],
        );
        edge.weight = (2.0 + 4.0) / 3.0; // attributed 2.0 + unsourced 4.0
        let rendered = render(
            "cef2e28b-43f0-4b6c-8201-abab0785399f",
            &snapshot(vec![edge]),
            Deadline::unbounded(),
        )
        .unwrap();
        assert_eq!(rendered.batches, 2);
        let unsourced: Vec<&str> = rendered
            .stream
            .lines()
            .filter(|line| line.contains(UNSOURCED_SOURCE) || line.contains("\"weight\":4.0"))
            .collect();
        assert_eq!(
            unsourced.len(),
            2,
            "one reserved header, one residual assertion: {}",
            rendered.stream
        );
    }

    /// The promote verb's existence check (ADR 0018): a passage or a
    /// LIVE attribution counts as presence; a count-0 attribution is
    /// retraction residue and must not — an id present only that way
    /// would promote as an empty no-op instead of refusing.
    #[test]
    fn available_sources_sees_passages_and_live_attributions_only() {
        let edge = association(
            1,
            vec![
                Attribution {
                    source: "live.md".to_string(),
                    weight: 1.0,
                    count: 1,
                    paragraph: None,
                },
                Attribution {
                    source: "dead.md".to_string(),
                    weight: 0.0,
                    count: 0,
                    paragraph: None,
                },
            ],
        );
        let mut snapshot = snapshot(vec![edge]);
        snapshot.passages = vec![("note.md".to_string(), PassageRecord::for_tests("原文"))];

        let available = available_sources(&snapshot);
        assert!(available.contains("note.md"), "a passage is presence");
        assert!(
            available.contains("live.md"),
            "a live attribution is presence"
        );
        assert!(
            !available.contains("dead.md"),
            "retraction residue is not presence: {available:?}"
        );
    }

    /// The promote verb's filter (ADR 0018): each edge keeps only the
    /// named sources' live shares with count/weight recomputed from
    /// what is kept, edges left with nothing drop, and — because
    /// attributed count now equals total by construction — the
    /// rendered stream carries no `export:unsourced` residual batch.
    #[test]
    fn filtering_to_sources_keeps_only_their_shares_and_no_residual() {
        let keep: BTreeSet<String> = ["a.md".to_string()].into();
        let shared = association(
            4,
            vec![
                // Two assertions summing to 3.0: the recomputed weight
                // must be the mean (1.5), never the product's shape.
                Attribution {
                    source: "a.md".to_string(),
                    weight: 3.0,
                    count: 2,
                    paragraph: Some(4),
                },
                Attribution {
                    source: "b.md".to_string(),
                    weight: 1.0,
                    count: 1,
                    paragraph: None,
                },
                // The retracted share of the kept source stays dead.
                Attribution {
                    source: "a.md".to_string(),
                    weight: 0.0,
                    count: 0,
                    paragraph: None,
                },
            ],
        );
        let mut theirs = association(
            1,
            vec![Attribution {
                source: "b.md".to_string(),
                weight: 1.0,
                count: 1,
                paragraph: None,
            }],
        );
        theirs.object = "別件".to_string();
        let mut snapshot = snapshot(vec![shared, theirs]);
        snapshot.passages = vec![
            ("a.md".to_string(), PassageRecord::for_tests("甲")),
            ("b.md".to_string(), PassageRecord::for_tests("乙")),
        ];
        snapshot.schema = Some(warn_schema_document());

        let filtered = filter_to_sources(snapshot, &keep);
        assert_eq!(filtered.associations.len(), 1, "b.md's own edge drops");
        let edge = &filtered.associations[0];
        assert_eq!(edge.count, 2, "only a.md's live share remains");
        assert_eq!(edge.weight, 1.5, "sum 3.0 over count 2 — the mean");
        assert_eq!(edge.attributions.len(), 1);
        assert_eq!(edge.attributions[0].source, "a.md");
        assert_eq!(
            filtered.passages.len(),
            1,
            "passages filter by source id too"
        );
        assert!(
            filtered.schema.is_none(),
            "a promotion never carries the scratch's schema"
        );

        let rendered = render(
            "017a80b6-80ac-4531-b4ca-a82c4659f007",
            &filtered,
            Deadline::unbounded(),
        )
        .unwrap();
        assert_eq!(rendered.batches, 1, "{}", rendered.stream);
        assert!(
            !rendered.stream.contains(UNSOURCED_SOURCE),
            "no residual may travel with a promotion: {}",
            rendered.stream
        );
        assert!(
            rendered.stream.contains("\"paragraph\":4"),
            "the kept share's locator survives: {}",
            rendered.stream
        );
    }

    #[test]
    fn fully_retracted_edges_render_as_nothing() {
        let rendered = render(
            "sake",
            &snapshot(vec![association(0, Vec::new())]),
            Deadline::unbounded(),
        )
        .unwrap();
        assert_eq!(rendered.association_lines, 0);
        assert_eq!(rendered.batches, 1, "the empty batch still carries create");
        assert!(rendered.stream.contains(EMPTY_SOURCE));
        assert!(rendered.stream.contains("\"description\":\"テスト\""));
    }

    /// An attribution already carrying UNSOURCED_SOURCE is the round
    /// trip coming back: it must fold into the sourceless residual (one
    /// reserved batch), NOT refuse — otherwise export cannot re-export
    /// its own imported output.
    #[test]
    fn an_unsourced_attribution_folds_back_instead_of_refusing() {
        let edge = association(
            2,
            vec![Attribution {
                source: UNSOURCED_SOURCE.to_string(),
                weight: 3.0,
                count: 2,
                paragraph: None,
            }],
        );
        let rendered = render(
            "cef2e28b-43f0-4b6c-8201-abab0785399f",
            &snapshot(vec![edge]),
            Deadline::unbounded(),
        )
        .unwrap();
        assert_eq!(rendered.batches, 1, "just the reserved batch");
        assert_eq!(rendered.association_lines, 2);
        assert!(
            rendered.stream.contains(UNSOURCED_SOURCE),
            "{}",
            rendered.stream
        );
        // Re-rendering the same reduced shape is a fixed point.
        assert!(!rendered.stream.contains("reserved"));
    }

    /// EMPTY_SOURCE cannot arise from a round trip (empty batches carry
    /// no associations), so a real attribution under it is manual
    /// misuse and still refuses.
    #[test]
    fn an_empty_source_attribution_still_refuses() {
        let edge = association(
            1,
            vec![Attribution {
                source: EMPTY_SOURCE.to_string(),
                weight: 1.0,
                count: 1,
                paragraph: None,
            }],
        );
        let refusal = render(
            "cef2e28b-43f0-4b6c-8201-abab0785399f",
            &snapshot(vec![edge]),
            Deadline::unbounded(),
        )
        .unwrap_err();
        assert!(refusal.contains("reserved"), "{refusal}");
    }

    #[test]
    fn aliases_ride_the_last_batch_and_edgeless_canonicals_drop() {
        let mut snapshot = snapshot(vec![association(
            1,
            vec![Attribution {
                source: "a.md".to_string(),
                weight: 1.0,
                count: 1,
                paragraph: None,
            }],
        )]);
        snapshot.concept_aliases = vec![
            ("Aomine".to_string(), "青嶺酒造".to_string()),
            ("orphan".to_string(), "退役した概念".to_string()),
        ];
        snapshot.label_aliases = vec![("toji".to_string(), "杜氏".to_string())];
        let rendered = render(
            "cef2e28b-43f0-4b6c-8201-abab0785399f",
            &snapshot,
            Deadline::unbounded(),
        )
        .unwrap();
        assert_eq!(rendered.aliases, 2);
        assert_eq!(rendered.aliases_dropped, 1);
        let last_lines: Vec<&str> = rendered.stream.lines().rev().take(2).collect();
        assert!(last_lines.iter().all(|line| line.contains("\"alias\"")));
        assert!(!rendered.stream.contains("orphan"));
    }

    /// The label-alias half of the drop rule: a label alias whose
    /// canonical LABEL carries no live association drops exactly like
    /// an edgeless concept canonical (the test above only exercises
    /// the concept loop). And the unpinned create line omits `pinned`
    /// entirely — `skip_serializing_if` — so old consumers keep
    /// reading a create object without the key.
    #[test]
    fn a_label_alias_to_a_dead_label_drops_and_unpinned_stays_unserialized() {
        let mut snapshot = snapshot(vec![association(
            1,
            vec![Attribution {
                source: "a.md".to_string(),
                weight: 1.0,
                count: 1,
                paragraph: None,
            }],
        )]);
        snapshot.label_aliases = vec![
            ("toji".to_string(), "杜氏".to_string()),
            ("orphan-label".to_string(), "廃止銘柄".to_string()),
        ];
        let rendered = render(
            "cef2e28b-43f0-4b6c-8201-abab0785399f",
            &snapshot,
            Deadline::unbounded(),
        )
        .unwrap();
        assert_eq!(rendered.aliases, 1, "the live 杜氏 alias");
        assert_eq!(rendered.aliases_dropped, 1, "the dead-label alias");
        assert!(!rendered.stream.contains("orphan-label"));
        assert!(
            !rendered.stream.contains("\"pinned\""),
            "an unpinned create line must omit the field: {}",
            rendered.stream
        );
    }

    /// One `group` renders as one `group` line, empties omitted,
    /// and the parser reads it back exactly — the `group` half of the
    /// stream's fixed point.
    #[test]
    fn a_group_renders_as_one_record_and_round_trips() {
        let record = StoredGroup {
            id: "00000000-0000-4000-9000-000000000001".to_string(),
            name: "kura".to_string(),
            description: "蔵まとめ".to_string(),
            context_ids: [
                "cef2e28b-43f0-4b6c-8201-abab0785399f",
                "1d8b4cf8-54cd-42f4-8688-49c4ce329da7",
            ]
            .iter()
            .map(|c| c.to_string())
            .collect(),
            group_ids: ["00000000-0000-4000-9000-000000000002".to_string()].into(),
        };
        let line = render_group(&record);
        assert_eq!(
            line,
            "{\"type\":\"group\",\"version\":\"2026-11-13\",\
             \"id\":\"00000000-0000-4000-9000-000000000001\",\"name\":\"kura\",\
             \"description\":\"蔵まとめ\",\"context_ids\":[\"1d8b4cf8-54cd-42f4-8688-49c4ce329da7\",\"cef2e28b-43f0-4b6c-8201-abab0785399f\"],\
             \"group_ids\":[\"00000000-0000-4000-9000-000000000002\"]}\n"
        );
        let stream = ingest::parse_stream(line.as_bytes()).unwrap();
        assert_eq!(stream.groups, vec![record]);

        let empty = StoredGroup::empty("00000000-0000-4000-9000-000000000002", "kid");
        let bare = render_group(&empty);
        assert_eq!(
            bare,
            "{\"type\":\"group\",\"version\":\"2026-11-13\",\
             \"id\":\"00000000-0000-4000-9000-000000000002\",\"name\":\"kid\"}\n"
        );
        let stream = ingest::parse_stream(bare.as_bytes()).unwrap();
        assert_eq!(stream.groups, vec![empty]);
    }

    fn warn_schema_document() -> crate::schema::SchemaDocument {
        crate::schema::SchemaDocument {
            record_type: crate::schema::SchemaType::Schema,
            version: Some(crate::format::FORMAT_VERSION.to_string()),
            mode: crate::schema::SchemaMode::Warn,
            closed_labels: false,
            types: [("醸造所".to_string(), crate::schema::TypeDef::default())]
                .into_iter()
                .collect(),
            relations: [(
                "杜氏".to_string(),
                crate::schema::RelationDef {
                    domain: ["醸造所".to_string()].into_iter().collect(),
                    range: BTreeSet::new(),
                },
            )]
            .into_iter()
            .collect(),
        }
    }

    /// `render_schema`'s exact bytes, and the round trip back through
    /// `parse_stream` — [`a_group_renders_as_one_record_and_round_trips`]'s
    /// `schema` twin (ADR 0009 §13). Unlike a `group` record, no
    /// field is ever omitted: every one of `SchemaDocument`'s fields is
    /// required on the wire, matching its own at-rest posture.
    #[test]
    fn a_schema_renders_as_one_record_and_round_trips() {
        let document = warn_schema_document();
        let line = render_schema("cef2e28b-43f0-4b6c-8201-abab0785399f", &document);
        assert_eq!(
            line,
            "{\"type\":\"schema\",\"version\":\"2026-11-13\",\"context_id\":\"cef2e28b-43f0-4b6c-8201-abab0785399f\",\"mode\":\"warn\",\
             \"closed_labels\":false,\"types\":{\"醸造所\":{\"is_a\":[]}},\
             \"relations\":{\"杜氏\":{\"domain\":[\"醸造所\"],\"range\":[]}}}\n"
        );
        let stream = ingest::parse_stream(line.as_bytes()).unwrap();
        assert_eq!(stream.schemas.len(), 1);
        assert_eq!(stream.schemas[0].0, "cef2e28b-43f0-4b6c-8201-abab0785399f");
        assert_eq!(stream.schemas[0].1.document(), &document);
    }

    /// `render`'s own gate (ADR 0009 §13): a `schema` record
    /// rides first, before any batch header, but ONLY when the
    /// `context` has a schema AND its mode is not `off` — the three
    /// cases side by side so a regression in the gate shows up as an
    /// exact diff, not a missing assertion.
    #[test]
    fn render_emits_a_schema_record_first_only_when_mode_is_not_off() {
        let edge = association(
            1,
            vec![Attribution {
                source: "a.md".to_string(),
                weight: 1.0,
                count: 1,
                paragraph: None,
            }],
        );

        let mut no_schema = snapshot(vec![edge.clone()]);
        no_schema.schema = None;
        let rendered = render(
            "cef2e28b-43f0-4b6c-8201-abab0785399f",
            &no_schema,
            Deadline::unbounded(),
        )
        .unwrap();
        assert!(
            !rendered.stream.contains("\"schema\""),
            "{}",
            rendered.stream
        );

        let mut off_schema = snapshot(vec![edge.clone()]);
        off_schema.schema = Some(crate::schema::SchemaDocument {
            mode: crate::schema::SchemaMode::Off,
            ..warn_schema_document()
        });
        let rendered = render(
            "cef2e28b-43f0-4b6c-8201-abab0785399f",
            &off_schema,
            Deadline::unbounded(),
        )
        .unwrap();
        assert!(
            !rendered.stream.contains("\"schema\""),
            "mode: off must not export — {}",
            rendered.stream
        );

        let mut warn_schema = snapshot(vec![edge]);
        warn_schema.schema = Some(warn_schema_document());
        let rendered = render(
            "cef2e28b-43f0-4b6c-8201-abab0785399f",
            &warn_schema,
            Deadline::unbounded(),
        )
        .unwrap();
        let first_line = rendered.stream.lines().next().unwrap();
        assert!(
            first_line.starts_with(
                "{\"type\":\"schema\",\"version\":\"2026-11-13\",\"context_id\":\"cef2e28b-43f0-4b6c-8201-abab0785399f\""
            ),
            "the schema record must ride first — {}",
            rendered.stream
        );
    }

    /// `stream_counts` is what a remote fetch has to report from
    /// instead of an in-process [`Rendered`]: two headers plus their
    /// association/alias lines count as 2 batches, 5 lines total.
    #[test]
    fn stream_counts_reads_batches_and_lines_back_out_of_a_stream() {
        let stream = concat!(
            "{\"type\": \"source\",\"context_id\":\"cef2e28b-43f0-4b6c-8201-abab0785399f\",\"id\":\"a.md\"}\n",
            "{\"subject\":\"s\",\"label\":\"l\",\"object\":\"o\",\"weight\":1.0}\n",
            "{\"type\": \"source\",\"context_id\":\"cef2e28b-43f0-4b6c-8201-abab0785399f\",\"id\":\"b.md\"}\n",
            "{\"subject\":\"s2\",\"label\":\"l2\",\"object\":\"o2\",\"weight\":2.0}\n",
            "{\"alias\":\"a\",\"canonical\":\"b\",\"kind\":\"concept\"}\n",
        );
        assert_eq!(stream_counts(stream), (2, 5));
    }

    #[test]
    fn stream_counts_ignores_blank_lines_and_non_object_lines() {
        let stream = "\n{\"type\": \"source\"}\n\n\"just a string\"\n";
        assert_eq!(stream_counts(stream), (1, 2));
    }

    fn plain_passage(text: &str) -> Arc<PassageRecord> {
        let (record, _) = PassageRecord::new(
            Arc::from(text),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            crate::passages::SourceMeta::default(),
        );
        record
    }

    /// Issue #753: a passage stored under EITHER reserved source id
    /// refuses before anything is written — `||`, not `&&`.
    #[test]
    fn a_passage_under_a_reserved_source_refuses_each_reserved_name() {
        for reserved in [UNSOURCED_SOURCE, EMPTY_SOURCE] {
            let mut snap = snapshot(Vec::new());
            snap.passages = vec![(reserved.to_string(), plain_passage("x"))];
            let refusal = render(
                "cef2e28b-43f0-4b6c-8201-abab0785399f",
                &snap,
                Deadline::unbounded(),
            )
            .expect_err("a reserved source id must refuse");
            assert!(refusal.contains("reserved by export"), "{refusal}");
        }
    }

    /// Issue #753: the report's passage count counts every passage the
    /// stream carries — pinned against a snapshot with more than one.
    #[test]
    fn the_passage_count_reports_every_passage_written() {
        let mut snap = snapshot(Vec::new());
        snap.passages = vec![
            ("a.md".to_string(), plain_passage("壱")),
            ("b.md".to_string(), plain_passage("弐")),
            ("c.md".to_string(), plain_passage("参")),
        ];
        let rendered = render(
            "cef2e28b-43f0-4b6c-8201-abab0785399f",
            &snap,
            Deadline::unbounded(),
        )
        .unwrap();
        assert_eq!(rendered.passages, 3);
        assert_eq!(rendered.batches, 3, "one batch per source");
        for text in ["壱", "弐", "参"] {
            assert!(
                rendered.stream.contains(text),
                "the counted passage '{text}' must also be IN the stream: {}",
                rendered.stream
            );
        }
    }

    /// Issue #753: every loop `render` runs checks the deadline — an
    /// already-expired one refuses from whichever loop the snapshot's
    /// shape reaches first, never rendering a partial stream.
    #[test]
    fn an_expired_deadline_refuses_from_every_reachable_loop() {
        let expired = Deadline::after(std::time::Duration::ZERO);

        let with_association = snapshot(vec![association(
            1,
            vec![Attribution {
                source: "a.md".to_string(),
                weight: 1.0,
                count: 1,
                paragraph: None,
            }],
        )]);
        let mut with_passage = snapshot(Vec::new());
        with_passage.passages = vec![("a.md".to_string(), plain_passage("x"))];
        let mut with_concept_alias = snapshot(Vec::new());
        with_concept_alias.concept_aliases = vec![("別名".to_string(), "青嶺".to_string())];
        let mut with_label_alias = snapshot(Vec::new());
        with_label_alias.label_aliases = vec![("略".to_string(), "所在地".to_string())];

        for (reaches, snap) in [
            ("the association loop", with_association),
            ("the passage loop", with_passage),
            ("the concept-alias loop", with_concept_alias),
            ("the label-alias loop", with_label_alias),
        ] {
            let refusal = render("cef2e28b-43f0-4b6c-8201-abab0785399f", &snap, expired)
                .expect_err(&format!("{reaches} must refuse on an expired deadline"));
            assert!(
                refusal.contains("deadline exceeded"),
                "{reaches}: {refusal}"
            );
        }
    }

    /// Through `render` the passage loop catches an expired deadline
    /// before a source's annotations, so their loop is driven directly.
    #[test]
    fn push_annotations_refuses_an_expired_deadline() {
        let notes = vec![Annotation {
            id: "n1".to_string(),
            paragraph: None,
            body: "note".to_string(),
            text_sha256: crate::sha256::sha256_hex(b"x"),
            created_at: 1,
            author: None,
        }];
        let mut stream = String::new();
        let refusal = push_annotations(
            &mut stream,
            &notes,
            Deadline::after(std::time::Duration::ZERO),
        )
        .unwrap_err();
        assert!(refusal.contains("deadline exceeded"), "{refusal}");
        assert_eq!(stream, "");
        assert_eq!(
            push_annotations(&mut stream, &notes, Deadline::unbounded()),
            Ok(1)
        );
        assert_eq!(stream.lines().count(), 1);
    }

    /// Through `render` an already-expired deadline is always caught
    /// first by the association loop (or `push_assertions`) that
    /// filled the bucket, so the locator-stripping walk is exercised
    /// directly: a passage-less bucket with lines must refuse too.
    #[test]
    fn strip_orphan_locators_refuses_an_expired_deadline() {
        let line = AssociationLine {
            subject: "青嶺",
            label: "所在地",
            object: "長野",
            weight: 1.0,
            paragraph: Some(0),
        };
        let mut buckets: BTreeMap<&str, Bucket> = BTreeMap::new();
        buckets.insert(
            "a.md",
            Bucket {
                lines: vec![line],
                passage: None,
            },
        );
        assert_eq!(
            strip_orphan_locators(&mut buckets, Deadline::after(std::time::Duration::ZERO)),
            Err(DeadlineExceeded.to_string())
        );
        strip_orphan_locators(&mut buckets, Deadline::unbounded()).unwrap();
        assert_eq!(buckets["a.md"].lines[0].paragraph, None);
    }
}
