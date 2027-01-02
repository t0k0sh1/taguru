//! Per-`context` passage store: the original text behind each source id,
//! resident in memory and durable through its own append-log.
//!
//! The predecessor kept passages in `{stem}.sources.json` and rewrote
//! the WHOLE file on every store — importing N documents wrote O(N²)
//! bytes, and every search re-read the file from disk. This store is
//! the same shape the graph itself uses: a compacted snapshot
//! (`{stem}.passages.bin`, watermark in the header) plus an append-log
//! (`{stem}.passages.wal.jsonl`, fsynced per batch), replayed above the
//! watermark on load. Unlike the graph's log, this one is not optional
//! hardening — it IS the write path; `TAGURU_WAL` does not apply here.
//!
//! Compaction is self-triggered from inside the write path (imports
//! have no flush ticker), and the trigger is a RATIO of the last
//! snapshot's size, not a fixed byte threshold: with a fixed threshold
//! K, a growing `context` compacts every K bytes and rewrites its whole
//! (growing) snapshot each time — Σ i·K is the same O(N²) this store
//! exists to remove, just with a friendlier constant. A ratio trigger
//! amortizes exactly like `Vec` doubling: each compaction writes at
//! most (1 + RATIO)× the previous snapshot, so total rewrite cost stays
//! linear in total stored bytes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

// parking_lot, not std::sync: a panic while a lock is held must not
// poison it and brick this context's passage reads and writes for the
// rest of the process (the same reasoning as the registry — see
// Cargo.toml).
use parking_lot::{Mutex, MutexGuard, RwLock};
use serde::{Deserialize, Serialize};

use crate::paragraph::{self, ParagraphSpan};
use crate::wal;

/// One source's submitted passage: the text, and optionally the
/// doc2query questions, section markers, and locators riding with it —
/// (paragraph index, question) pairs, (paragraph index, label) pairs,
/// and (paragraph index, locator) pairs a producer
/// (`taguru extract --questions`, the ingest batch format, or any
/// client) attached so question-shaped queries can land on
/// answer-shaped paragraphs, paragraphs can carry a section label,
/// and a paragraph can carry a typed citation locator (a page/slide/
/// sheet position, ADR 0007 §7) — all from the index side too. `meta`
/// is the source-level metadata (#167): a `meta.stored_at` of `None`
/// asks the store to stamp the write time itself (the HTTP path);
/// `Some` preserves a timestamp that already exists (the import path,
/// so an export → import round trip is lossless).
#[derive(Debug, Clone)]
pub(crate) struct PassageSubmission {
    pub(crate) text: String,
    pub(crate) questions: Vec<(u32, String)>,
    pub(crate) sections: Vec<(u32, String)>,
    pub(crate) locators: Vec<(u32, Locator)>,
    pub(crate) meta: SourceMeta,
}

impl PassageSubmission {
    /// A bare passage — the shape most tests submit.
    #[cfg(test)]
    pub(crate) fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            questions: Vec::new(),
            sections: Vec::new(),
            locators: Vec::new(),
            meta: SourceMeta::default(),
        }
    }
}

/// A typed citation locator (ADR 0007 §7.1): a page, slide, sheet, or
/// other position independent of `section`'s free-text heading label.
/// `kind` is an open string (`"page"`, `"slide"`, `"sheet"`, `"table"`,
/// and whatever a future connector needs) — deliberately not a closed
/// enum, so a new `kind` is an additive, compatible wire change. `value`
/// is a free-text string (`"12"`, `"A1:C4"`) since a locator's natural
/// representation varies by `kind`. Not to be confused with the
/// `(source, paragraph)` sense of "locator" used elsewhere in this
/// crate (e.g. `api::locator_keys`, `evaluate::AttributionLocator`) —
/// this is the typed citation payload itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Locator {
    pub kind: String,
    pub value: String,
}

/// Source-level metadata riding beside one passage (#167): when the
/// server stored it (`stored_at`, epoch seconds, stamped once on the
/// live write and carried in the WAL so replay never re-stamps), an
/// optional user-supplied document `date` (epoch seconds — the
/// document's own time, for corpora whose ingestion time says nothing
/// about them), and user tags. Wholesale-replaced with the passage on
/// re-store, like everything else in a submission. Sources stored
/// before this metadata existed have none of it — [`SourceFilter`]
/// pins what that absence means under each filter kind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SourceMeta {
    pub(crate) stored_at: Option<u64>,
    pub(crate) date: Option<u64>,
    /// Sorted and deduplicated by [`PassageRecord::new`] — the one
    /// validation point the live path and replay share.
    pub(crate) tags: Vec<String>,
}

/// The pre-lane source filter of `search_passages` (#167): a source is
/// eligible when it carries at least one of `tags` (any-of; an empty
/// list constrains nothing) AND its effective time — the user-supplied
/// `date` when present, else `stored_at` — falls inside the half-open
/// `[since, until)` window. Absent metadata is non-matching by
/// definition: a source with no tags fails any tag filter, and a
/// source with neither `date` nor `stored_at` (stored before metadata
/// existed) fails any time filter. With no filter at all, every source
/// is eligible and search behaves exactly as before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceFilter {
    /// Sorted and deduplicated by the API boundary, so equal filters
    /// serialize equally into cache keys.
    pub(crate) tags: Vec<String>,
    pub(crate) since: Option<u64>,
    pub(crate) until: Option<u64>,
}

impl SourceFilter {
    /// Whether one resident record passes this filter.
    pub(crate) fn matches(&self, record: &PassageRecord) -> bool {
        if self.since.is_some() || self.until.is_some() {
            let Some(effective) = record.meta.date.or(record.meta.stored_at) else {
                return false;
            };
            if self.since.is_some_and(|since| effective < since) {
                return false;
            }
            if self.until.is_some_and(|until| effective >= until) {
                return false;
            }
        }
        self.tags.is_empty()
            || self
                .tags
                .iter()
                .any(|tag| record.meta.tags.binary_search(tag).is_ok())
    }
}

/// What one store call accomplished, question/section/locator
/// bookkeeping included: out-of-range questions, sections, and
/// locators are dropped one by one (the paragraph they name does not
/// exist in the text they rode in with), never failing the passages
/// they accompanied.
#[derive(Debug, Default)]
pub(crate) struct StoreOutcome {
    pub(crate) stored: usize,
    pub(crate) questions_stored: usize,
    pub(crate) questions_dropped: usize,
    pub(crate) sections_stored: usize,
    pub(crate) sections_dropped: usize,
    pub(crate) locators_stored: usize,
    pub(crate) locators_dropped: usize,
}

/// How many of `questions`/`sections`/`locators` name a paragraph
/// outside `paragraph_count` — the same range check
/// [`PassageRecord::new`] applies when it filters, exposed standalone
/// so a caller can get the counts without building the record:
/// `preview_batch`'s read-only twin of `apply_batch` calls this to
/// report what a real store would drop. Sections and locators
/// additionally count paragraphs claimed more than once — see
/// [`filter_markers`].
pub(crate) fn preview_drops(
    paragraph_count: usize,
    questions: &[(u32, String)],
    sections: &[(u32, String)],
    locators: &[(u32, Locator)],
) -> (usize, usize, usize) {
    let out_of_range = |&&(paragraph, _): &&(u32, String)| paragraph as usize >= paragraph_count;
    (
        questions.iter().filter(out_of_range).count(),
        filter_markers(sections, paragraph_count).1,
        filter_markers(locators, paragraph_count).1,
    )
}

/// Keeps only markers (section labels, locators) naming a paragraph
/// within `paragraph_count`, then collapses same-paragraph entries to
/// the last one submitted — a marker is a start-or-only reference, and
/// each resolver (`PassageRecord::section_for`, `PassageRecord::
/// locator_for`) can only ever surface one value per paragraph, so an
/// earlier marker for a paragraph that has a later one can never be
/// reached again once stored. Dropping it here instead (rather than
/// letting it ride into storage unreachable forever) matches the
/// store's last-write-wins convention and keeps the drop count honest.
/// Returns the survivors, sorted by paragraph as `PassageRecord`
/// stores them, and how many entries — out of range or shadowed — were
/// dropped. The one place this is decided, so `PassageRecord::new` and
/// `preview_drops` can never disagree about which markers a submission
/// keeps. Generic over the marker's payload (`String` for sections,
/// [`Locator`] for locators) since both share the exact same
/// filter/collapse/sort rule.
fn filter_markers<T: Clone>(
    markers: &[(u32, T)],
    paragraph_count: usize,
) -> (Vec<(u32, T)>, usize) {
    let mut seen = std::collections::HashSet::new();
    let mut kept: Vec<(u32, T)> = markers
        .iter()
        .rev()
        .filter(|(paragraph, _)| (*paragraph as usize) < paragraph_count && seen.insert(*paragraph))
        .cloned()
        .collect();
    kept.sort_by_key(|&(paragraph, _)| paragraph);
    let dropped = markers.len() - kept.len();
    (kept, dropped)
}

/// How many questions/sections/locators [`PassageRecord::new`] (or its
/// standalone twin [`preview_drops`]) dropped — a named struct rather
/// than a same-typed `usize` tuple, since three positional counts this
/// size apart are easy to transpose without the compiler noticing.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct DropCounts {
    pub(crate) questions: usize,
    pub(crate) sections: usize,
    pub(crate) locators: usize,
}

/// One source's resident passage: the byte-exact text, its paragraph
/// spans (computed once per residency, never persisted — the split
/// function is deterministic, so the spans are as durable as the text
/// they index), its stored questions, and its stored section and
/// locator markers — all validated against those spans and sorted by
/// paragraph. Handed out as `Arc`, so search and the index/vector
/// lanes walk paragraphs without holding the store lock and without
/// copying text.
#[derive(Debug)]
pub(crate) struct PassageRecord {
    pub(crate) text: Arc<str>,
    pub(crate) paragraphs: Vec<ParagraphSpan>,
    pub(crate) questions: Vec<(u32, String)>,
    /// (paragraph index of section start, label) pairs, sorted by
    /// paragraph, at most one per paragraph — a section implicitly
    /// extends until the next marker or the end of the passage.
    /// Populated by the ingest batch format's `section` line (see
    /// `ingest.rs`); resolved through `section_for`. See
    /// [`filter_markers`] for how a paragraph claimed more than once
    /// is resolved before it ever reaches here.
    pub(crate) sections: Vec<(u32, String)>,
    /// (paragraph index, [`Locator`]) pairs, sorted by paragraph, at
    /// most one per paragraph — unlike `sections`, a locator does
    /// **not** extend to the next paragraph (ADR 0007 §7.2): it names
    /// only the paragraph a connector or batch line pinned it to.
    /// Populated by the ingest batch format's `locator` line;
    /// resolved through `locator_for`. See [`filter_markers`] for how
    /// a paragraph claimed more than once is resolved before it ever
    /// reaches here.
    pub(crate) locators: Vec<(u32, Locator)>,
    /// Source-level metadata (#167); tags sorted and deduplicated by
    /// [`Self::new`], so [`SourceFilter::matches`] can binary-search.
    pub(crate) meta: SourceMeta,
}

impl PassageRecord {
    /// Builds the record, keeping only questions, section markers, and
    /// locators whose paragraph exists in THIS text's split — the one
    /// validation point both the live path and replay go through, so
    /// they can never disagree. Sections and locators are additionally
    /// collapsed to one per paragraph (see [`filter_markers`]);
    /// metadata tags are sorted and deduplicated here for the same
    /// reason. Returns how many of each were dropped.
    pub(crate) fn new(
        text: Arc<str>,
        questions: Vec<(u32, String)>,
        sections: Vec<(u32, String)>,
        locators: Vec<(u32, Locator)>,
        mut meta: SourceMeta,
    ) -> (Arc<Self>, DropCounts) {
        let paragraphs = paragraph::split(&text);
        let questions_offered = questions.len();
        let mut questions: Vec<(u32, String)> = questions
            .into_iter()
            .filter(|&(paragraph, _)| (paragraph as usize) < paragraphs.len())
            .collect();
        questions.sort_by_key(|&(paragraph, _)| paragraph);
        let questions_dropped = questions_offered - questions.len();
        let (sections, sections_dropped) = filter_markers(&sections, paragraphs.len());
        let (locators, locators_dropped) = filter_markers(&locators, paragraphs.len());
        meta.tags.sort();
        meta.tags.dedup();
        (
            Arc::new(Self {
                text,
                paragraphs,
                questions,
                sections,
                locators,
                meta,
            }),
            DropCounts {
                questions: questions_dropped,
                sections: sections_dropped,
                locators: locators_dropped,
            },
        )
    }

    /// Constructor for sibling modules' unit tests.
    #[cfg(test)]
    pub(crate) fn for_tests(text: &str) -> Arc<Self> {
        Self::new(
            Arc::from(text),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            SourceMeta::default(),
        )
        .0
    }

    /// [`Self::for_tests`] with doc2query questions attached.
    #[cfg(test)]
    pub(crate) fn for_tests_with_questions(text: &str, questions: Vec<(u32, String)>) -> Arc<Self> {
        Self::new(
            Arc::from(text),
            questions,
            Vec::new(),
            Vec::new(),
            SourceMeta::default(),
        )
        .0
    }

    /// The paragraph texts behind the spans, in order.
    pub(crate) fn paragraph_texts(&self) -> impl Iterator<Item = (&ParagraphSpan, &str)> {
        self.paragraphs
            .iter()
            .map(|span| (span, &self.text[span.start as usize..span.end as usize]))
    }

    /// One paragraph's span and text by its index — the single-lookup
    /// counterpart of `paragraph_texts`, and the slice both
    /// `search_passages` and the citation endpoint share so their
    /// excerpts can never drift apart.
    pub(crate) fn paragraph(&self, index: usize) -> Option<(&ParagraphSpan, &str)> {
        self.paragraphs
            .get(index)
            .map(|span| (span, &self.text[span.start as usize..span.end as usize]))
    }

    /// The section governing a paragraph — the nearest start marker at
    /// or before `index`, extending until the next marker or the end
    /// of the passage. `None` before the first marker, past the end,
    /// or when the record carries no sections at all. Used by
    /// `AppState::resolve_markers` to label attributions on
    /// association reads (recall, query, explore, activate,
    /// unreachable_from), and by `AppState::citation` to label its
    /// single excerpt.
    pub(crate) fn section_for(&self, index: usize) -> Option<&str> {
        if index >= self.paragraphs.len() {
            return None;
        }
        let pos = self
            .sections
            .partition_point(|&(start, _)| (start as usize) <= index);
        pos.checked_sub(1).map(|i| self.sections[i].1.as_str())
    }

    /// The locator naming a paragraph — an exact match on `index`,
    /// never a nearest-marker walk-back like [`Self::section_for`]:
    /// a locator (ADR 0007 §7.2) does not extend to the next
    /// paragraph, since a table's or slide's locator names only the
    /// paragraphs it itself produced. `None` when `index` is out of
    /// range, or no locator was ever recorded for that exact
    /// paragraph. Used the same way `section_for` is used, by
    /// `AppState::resolve_markers` and `AppState::citation`.
    pub(crate) fn locator_for(&self, index: usize) -> Option<&Locator> {
        if index >= self.paragraphs.len() {
            return None;
        }
        let index = index as u32;
        self.locators
            .binary_search_by_key(&index, |&(paragraph, _)| paragraph)
            .ok()
            .map(|i| &self.locators[i].1)
    }
}

/// One passage mutation — this log's whole vocabulary. Same
/// internally-tagged shape as the graph's `WalOp`, but its own enum in
/// its own file: each log speaks one vocabulary (see `wal::WalRecord`).
/// Both ops are last-write-wins, so a replay overlapping the snapshot
/// re-applies harmlessly — the watermark still gates it, but a bug
/// there degrades to wasted work, not corruption (unlike `associate`,
/// which accumulates). `questions`, `sections`, `locators`, and the
/// metadata trio (`stored_at`/`date`/`tags`, #167) are all additive
/// (older logs simply have none) and carry the submission AS OFFERED — validation
/// happens in `PassageRecord::new`, identically on the live path and
/// on replay. `stored_at` is the exception that proves the rule: the
/// live write stamps it ONCE while building this op, so replay reads
/// the logged value and can never re-stamp.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum PassageOp {
    Store {
        source: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        questions: Vec<(u32, String)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sections: Vec<(u32, String)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        locators: Vec<(u32, Locator)>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stored_at: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        date: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tags: Vec<String>,
    },
    Retract {
        source: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        keep_annotations: bool,
    },
    Annotate {
        source: String,
        annotation: Annotation,
    },
    Unannotate {
        source: String,
        id: String,
    },
}

/// A reader's comment on one source, or on one of its paragraphs
/// (#1208, ADR 0067). Lives beside the passage record, never inside it,
/// so re-storing the source leaves it in place; `text_sha256` is the
/// annotated text's hash at writing time, which is how a read tells a
/// still-current annotation from a stale one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Annotation {
    pub(crate) id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) paragraph: Option<u32>,
    pub(crate) body: String,
    pub(crate) text_sha256: String,
    pub(crate) created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) author: Option<String>,
}

fn staleness(record: Option<&PassageRecord>) -> impl FnMut(&Annotation) -> bool + '_ {
    let mut current: HashMap<Option<u32>, Option<String>> = HashMap::new();
    move |annotation| {
        current
            .entry(annotation.paragraph)
            .or_insert_with(|| annotated_text_sha256(record, annotation.paragraph))
            .as_deref()
            != Some(annotation.text_sha256.as_str())
    }
}

fn annotated_text_sha256(record: Option<&PassageRecord>, paragraph: Option<u32>) -> Option<String> {
    let record = record?;
    let text = match paragraph {
        None => &*record.text,
        Some(index) => record.paragraph(index as usize)?.1,
    };
    Some(crate::sha256::sha256_hex(text.as_bytes()))
}

/// Whether a source retraction removes its passage, or leaves it for
/// the replacement the same import batch stores next (#1221): a
/// passage removed ahead of a store that then fails would strand the
/// source's annotations on no passage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PassageOnRetract {
    Remove,
    LeaveForReplacement,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Retracted {
    pub(crate) passage: bool,
    pub(crate) annotations: usize,
}

#[derive(Debug)]
pub(crate) enum AnnotateError {
    UnknownSource,
    ParagraphOutOfRange { paragraphs: usize },
    Io(io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AnnotationView {
    pub(crate) source: String,
    pub(crate) annotation: Annotation,
    pub(crate) stale: bool,
}

fn annotation_bytes(source: &str, annotation: &Annotation) -> usize {
    source.len()
        + annotation.id.len()
        + annotation.body.len()
        + annotation.text_sha256.len()
        + annotation.author.as_ref().map_or(0, String::len)
        + SOURCE_OVERHEAD
}

/// Every passage as (source, record-handle), and every annotation by
/// source in write order.
pub(crate) type PassagesWithAnnotations = (
    Vec<(String, Arc<PassageRecord>)>,
    BTreeMap<String, Vec<Annotation>>,
);

fn held_annotation_ids(annotations: &BTreeMap<String, Vec<Annotation>>) -> HashSet<&str> {
    annotations
        .values()
        .flatten()
        .map(|annotation| annotation.id.as_str())
        .collect()
}

fn apply_to_annotations(
    annotations: &mut BTreeMap<String, Vec<Annotation>>,
    op: &PassageOp,
) -> (usize, usize) {
    match op {
        PassageOp::Store { .. }
        | PassageOp::Retract {
            keep_annotations: true,
            ..
        } => (0, 0),
        PassageOp::Retract { source, .. } => {
            let removed = annotations.remove(source).unwrap_or_default();
            (
                0,
                removed
                    .iter()
                    .map(|annotation| annotation_bytes(source, annotation))
                    .sum(),
            )
        }
        PassageOp::Annotate { source, annotation } => {
            let list = annotations.entry(source.clone()).or_default();
            let added = annotation_bytes(source, annotation);
            match list
                .iter_mut()
                .find(|existing| existing.id == annotation.id)
            {
                Some(existing) => {
                    let removed = annotation_bytes(source, existing);
                    *existing = annotation.clone();
                    (added, removed)
                }
                None => {
                    list.push(annotation.clone());
                    (added, 0)
                }
            }
        }
        PassageOp::Unannotate { source, id } => {
            let Some(list) = annotations.get_mut(source) else {
                return (0, 0);
            };
            let Some(position) = list.iter().position(|existing| &existing.id == id) else {
                return (0, 0);
            };
            let removed = list.remove(position);
            if list.is_empty() {
                annotations.remove(source);
            }
            (0, annotation_bytes(source, &removed))
        }
    }
}

/// The wall clock as epoch seconds — the one place the passage store
/// reads it, so `stored_at` stamping has exactly one origin. The
/// pre-epoch fallback follows `ship.rs`'s fence stamping: a clock set
/// before 1970 is an operator problem this store cannot repair.
fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Per-source-id rough constant for the resident estimate, matching
/// the spirit of `VectorStore::footprint`'s entry overhead.
const SOURCE_OVERHEAD: usize = 64;

/// Compaction floor: below this much pending log, never compact — a
/// young `context` should not rewrite its snapshot over every trickle.
const COMPACT_FLOOR_BYTES: u64 = 4 * 1024 * 1024;
/// Compact when the pending log outgrows RATIO × the last snapshot
/// (see the module doc for why a ratio, never a fixed threshold).
const COMPACT_RATIO: u64 = 1;
const COMPACTION_RETRY: Duration = Duration::from_secs(30);

const SNAPSHOT_MAGIC: &[u8; 8] = b"TAGURUS7";
const S6_SNAPSHOT_MAGIC: &[u8; 8] = b"TAGURUS6";
/// The pre-locator snapshot format: S6's layout minus the per-source
/// locator block (ADR 0007 §7). Read forever, written never again.
const S5_SNAPSHOT_MAGIC: &[u8; 8] = b"TAGURUS5";
/// The pre-metadata snapshot format: S5's layout minus the per-source
/// stored_at/date/tags block (#167). Read forever, written never
/// again.
const S4_SNAPSHOT_MAGIC: &[u8; 8] = b"TAGURUS4";
/// The pre-checksum snapshot format: S4's layout minus the CRC-32C
/// footer, so its bytes can only be parsed, never verified. Read
/// forever, written never again.
const S3_SNAPSHOT_MAGIC: &[u8; 8] = b"TAGURUS3";
/// The pre-sections snapshot format: same layout minus the per-source
/// section blocks. Read forever, written never again.
const S2_SNAPSHOT_MAGIC: &[u8; 8] = b"TAGURUS2";
/// The pre-doc2query snapshot format: same layout minus both the
/// question and section blocks. Read forever, written never again.
const LEGACY_SNAPSHOT_MAGIC: &[u8; 8] = b"TAGURUS1";

#[derive(Debug)]
struct PassageStoreInner {
    /// source id → resident record (byte-exact text + paragraph
    /// spans). `Arc` so a bulk reader clones handles, not text, and
    /// walks them without holding this lock.
    sources: BTreeMap<String, Arc<PassageRecord>>,
    annotations: BTreeMap<String, Vec<Annotation>>,
    /// The next log sequence this store hands out. Lives INSIDE this
    /// lock, beside the map it numbers: compaction must read "the map
    /// and how far the log got" as one consistent snapshot, or it could
    /// truncate records the map state it wrote never contained.
    next_seq: u64,
    /// Bytes appended to the log since the last successful truncation.
    /// Only a truncation that actually ran resets it — a compaction
    /// that skipped truncating (a write landed mid-serialize) must not,
    /// or the counter drifts below the file's real size.
    log_bytes: u64,
    /// Size of the last snapshot whose compaction finished — the ratio
    /// trigger's base.
    snapshot_bytes: u64,
    /// Size of the snapshot file on disk. Ahead of `snapshot_bytes`
    /// while a published snapshot's directory fsync has not succeeded.
    snapshot_file_bytes: u64,
    /// Running Σ(key + text + overhead), so `footprint` is O(1).
    resident_bytes: usize,
    /// Lifetime observability: how many compactions ran, and how many
    /// snapshot bytes they wrote in total. The linearity regression
    /// test pins the latter against total stored bytes.
    compactions: u64,
    snapshot_bytes_written: u64,
    compaction_failed_at: Option<Instant>,
    pending_log_compacted_at: Option<Instant>,
}

impl PassageStoreInner {
    fn passage_handles(&self) -> Vec<(String, Arc<PassageRecord>)> {
        self.sources
            .iter()
            .map(|(source, record)| (source.clone(), Arc::clone(record)))
            .collect()
    }
}

/// One `context`'s passages. `writer` serializes mutators so log order
/// equals seq order and a compaction never truncates under a
/// concurrent append's feet; readers only ever take `inner`, so a
/// search is never blocked by an fsync.
#[derive(Debug)]
pub(crate) struct PassageStore {
    writer: Mutex<()>,
    inner: RwLock<PassageStoreInner>,
    snapshot_path: PathBuf,
    log_path: PathBuf,
    /// The pre-migration `.sources.json`, retired by the first
    /// successful compaction — its contents are in the snapshot from
    /// that moment, and only then may the old file go.
    legacy_path: PathBuf,
    /// Backstop ceiling on the pending log (0 = unlimited). A healthy
    /// store compacts at RATIO × snapshot, so the log legitimately
    /// reaches that size; the ceiling exists for a compaction that is
    /// failing outright and engages only past BOTH this value and 2×
    /// the last snapshot — a big `context` near its natural trigger is
    /// never refused.
    max_log_bytes: u64,
    unshipped_writes: Option<Arc<crate::ship::UnshippedWrites>>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PassagesDiskBytes {
    pub(crate) snapshot: u64,
    pub(crate) log: u64,
}

/// Tally from one `append_and_apply_locked` call. A named struct
/// rather than a same-typed `usize` tuple — six positional counts
/// this size apart are easy to transpose without the compiler
/// noticing.
#[derive(Debug, Default)]
struct AppliedCounts {
    questions_stored: usize,
    questions_dropped: usize,
    sections_stored: usize,
    sections_dropped: usize,
    locators_stored: usize,
    locators_dropped: usize,
}

impl PassageStore {
    /// Loads a `context`'s passages, `ensure_hot`-shaped: pick the base —
    /// the snapshot if one exists, else the legacy `.sources.json`
    /// (watermark 0), else empty (watermark 0) — then UNCONDITIONALLY
    /// replay the log above the base's watermark. Legacy data thereby
    /// needs no special migration step: writes logged after a legacy
    /// load are ordinary above-watermark records, correct across any
    /// crash before the first compaction.
    ///
    /// The snapshot and the log hold acknowledged writes that exist
    /// nowhere else, so corruption in either is an error, not a shrug.
    /// The legacy file keeps its historical contract (unreadable means
    /// empty) — refusing to boot over a file the old code tolerated
    /// would turn an upgrade into an outage.
    /// `heal` heals a torn WAL tail in place (the server's boot) or
    /// leaves the file untouched and returns the tail's `TornTail` shape
    /// so a read-only caller — `taguru inspect` — can report it (`Ok`'s
    /// second element; `None` when the log ends clean or was healed).
    /// `Ok`'s third element counts log records that carried no checksum
    /// (pre-checksum writers) — meaningful only on the heal=false path,
    /// where inspect reports how much of the log was actually verified;
    /// the healing path reports 0 without counting.
    pub(crate) fn load(
        snapshot_path: PathBuf,
        legacy_path: &Path,
        log_path: PathBuf,
        max_log_bytes: usize,
        heal: bool,
    ) -> io::Result<(Self, Option<wal::TornTail>, usize)> {
        let (sources, mut annotations, watermark, snapshot_bytes) = match fs::read(&snapshot_path) {
            Ok(bytes) => {
                let size = bytes.len() as u64;
                let (sources, annotations, watermark) =
                    snapshot_from_bytes(&bytes).ok_or_else(|| {
                        // The path goes to the log, not into the error: this
                        // one travels all the way out to a client as the body
                        // of `passages_unreadable`'s 500, and the server's
                        // filesystem layout is not the caller's business. The
                        // operator reading the log gets the whole story; the
                        // caller gets what it can act on.
                        tracing::error!("corrupt passage snapshot at {}", snapshot_path.display());
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "corrupt passage snapshot — it holds acknowledged passages, restore \
                         it from backup",
                        )
                    })?;
                (sources, annotations, watermark, size)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut sources = BTreeMap::new();
                for (source, text) in read_legacy(legacy_path) {
                    let text = bounded_text(&source, text, "the legacy sources file")?;
                    sources.insert(
                        source,
                        PassageRecord::new(
                            Arc::from(text),
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                            SourceMeta::default(),
                        )
                        .0,
                    );
                }
                (sources, BTreeMap::new(), 0, 0)
            }
            Err(error) => return Err(error),
        };

        let mut sources: BTreeMap<String, Arc<PassageRecord>> = sources;
        // The server heals a torn tail in place (and `replay` logs it);
        // inspect passes heal=false to leave the file as it found it and
        // learn the torn size instead. Both decode the same ops, so an
        // inspection that says ok means the server's load will succeed too.
        let (ops, top, torn, unchecked) = if heal {
            let (ops, top) = wal::replay::<PassageOp>(&log_path, watermark).map_err(|error| {
                tracing::error!("passage log at {} unreadable: {error}", log_path.display());
                io::Error::new(
                    error.kind(),
                    "the passage log is unreadable — the server log names the record; restore \
                     the context from backup",
                )
            })?;
            (ops, top, None, 0)
        } else {
            wal::replay_readonly::<PassageOp>(&log_path, watermark)?
        };
        for op in ops {
            apply_to_annotations(&mut annotations, &op);
            match op {
                PassageOp::Store {
                    source,
                    text,
                    questions,
                    sections,
                    locators,
                    stored_at,
                    date,
                    tags,
                } => {
                    let text = bounded_text(&source, text, "the passages WAL")?;
                    sources.insert(
                        source,
                        PassageRecord::new(
                            Arc::from(text),
                            questions,
                            sections,
                            locators,
                            SourceMeta {
                                stored_at,
                                date,
                                tags,
                            },
                        )
                        .0,
                    );
                }
                PassageOp::Retract { source, .. } => {
                    sources.remove(&source);
                }
                PassageOp::Annotate { .. } | PassageOp::Unannotate { .. } => {}
            }
        }
        let log_bytes = match fs::metadata(&log_path) {
            Ok(meta) => meta.len(),
            Err(_) => 0,
        };
        let resident_bytes = sources
            .iter()
            .map(|(source, record)| record_bytes(source, record))
            .sum::<usize>()
            + annotations
                .iter()
                .flat_map(|(source, list)| list.iter().map(move |annotation| (source, annotation)))
                .map(|(source, annotation)| annotation_bytes(source, annotation))
                .sum::<usize>();

        Ok((
            Self {
                writer: Mutex::new(()),
                inner: RwLock::new(PassageStoreInner {
                    sources,
                    annotations,
                    next_seq: top + 1,
                    log_bytes,
                    snapshot_bytes,
                    snapshot_file_bytes: snapshot_bytes,
                    resident_bytes,
                    compactions: 0,
                    snapshot_bytes_written: 0,
                    compaction_failed_at: None,
                    pending_log_compacted_at: None,
                }),
                snapshot_path,
                log_path,
                legacy_path: legacy_path.to_path_buf(),
                max_log_bytes: max_log_bytes as u64,
                unshipped_writes: None,
            },
            torn,
            unchecked,
        ))
    }

    pub(crate) fn recording_in(
        mut self,
        unshipped_writes: &Arc<crate::ship::UnshippedWrites>,
    ) -> Self {
        self.unshipped_writes = Some(Arc::clone(unshipped_writes));
        self
    }

    /// Merge-upserts a batch, log-first: fsync the ops, then apply —
    /// on `Err` nothing was applied and nothing must be assumed
    /// durable. `stored` keeps the historical contract (how many the
    /// request carried, not how many keys were new); the question
    /// tallies say how many rode in and how many named a paragraph
    /// that does not exist in their own text.
    pub(crate) fn store(
        &self,
        passages: BTreeMap<String, PassageSubmission>,
    ) -> io::Result<StoreOutcome> {
        // Paragraph spans use u32 offsets. Every ingress today sits far
        // below this (the 8 MiB import cap, the HTTP body cap), but the
        // body cap is operator-tunable — refuse cleanly here rather
        // than let a 4 GiB text reach the splitter's assert.
        if let Some((source, submission)) = passages
            .iter()
            .find(|(_, submission)| submission.text.len() > u32::MAX as usize)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "passage '{source}' is {} bytes; passages are capped at 4 GiB",
                    submission.text.len()
                ),
            ));
        }
        // `stored_at` is stamped here, exactly once, as the op is
        // built: the WAL carries the stamped value, so replay (which
        // rebuilds records from these same ops) can never re-stamp a
        // write with a later clock. A submission arriving with its own
        // `stored_at` (the import path restoring an export) keeps it.
        let ops: Vec<PassageOp> = passages
            .into_iter()
            .map(|(source, submission)| PassageOp::Store {
                source,
                text: submission.text,
                questions: submission.questions,
                sections: submission.sections,
                locators: submission.locators,
                stored_at: submission.meta.stored_at.or_else(|| Some(now_epoch_secs())),
                date: submission.meta.date,
                tags: submission.meta.tags,
            })
            .collect();
        let count = ops.len();
        if count == 0 {
            return Ok(StoreOutcome::default());
        }
        let writer = self.writer.lock();
        self.make_room_below_backstop(&writer)?;
        let counts = self.append_and_apply_locked(&writer, &ops)?;
        Ok(StoreOutcome {
            stored: count,
            questions_stored: counts.questions_stored,
            questions_dropped: counts.questions_dropped,
            sections_stored: counts.sections_stored,
            sections_dropped: counts.sections_dropped,
            locators_stored: counts.locators_stored,
            locators_dropped: counts.locators_dropped,
        })
    }

    pub(crate) fn retract(&self, source: &str) -> io::Result<Retracted> {
        let writer = self.writer.lock();
        let retracted = {
            let inner = self.inner.read();
            Retracted {
                passage: inner.sources.contains_key(source),
                annotations: inner.annotations.get(source).map_or(0, Vec::len),
            }
        };
        if retracted == Retracted::default() {
            return Ok(retracted);
        }
        let ops = [PassageOp::Retract {
            source: source.to_string(),
            keep_annotations: false,
        }];
        self.append_and_apply_locked(&writer, &ops)?;
        Ok(retracted)
    }

    pub(crate) fn annotate(
        &self,
        source: &str,
        paragraph: Option<u32>,
        body: String,
        author: Option<String>,
        id: String,
    ) -> Result<Annotation, AnnotateError> {
        let writer = self.writer.lock();
        let text_sha256 = {
            let inner = self.inner.read();
            let record = inner
                .sources
                .get(source)
                .ok_or(AnnotateError::UnknownSource)?;
            annotated_text_sha256(Some(record), paragraph).ok_or(
                AnnotateError::ParagraphOutOfRange {
                    paragraphs: record.paragraphs.len(),
                },
            )?
        };
        self.make_room_below_backstop(&writer)
            .map_err(AnnotateError::Io)?;
        let annotation = Annotation {
            id,
            paragraph,
            body,
            text_sha256,
            created_at: now_epoch_secs(),
            author,
        };
        let ops = [PassageOp::Annotate {
            source: source.to_string(),
            annotation: annotation.clone(),
        }];
        self.append_and_apply_locked(&writer, &ops)
            .map_err(AnnotateError::Io)?;
        Ok(annotation)
    }

    /// Adds the annotations whose id this store does not already hold
    /// on any source, in order, and returns how many it added. A
    /// standing annotation is never rewritten, so a repeat adds
    /// nothing. A source with no passage takes none.
    pub(crate) fn merge_annotations(
        &self,
        source: &str,
        annotations: &[Annotation],
    ) -> io::Result<usize> {
        let writer = self.writer.lock();
        let ops: Vec<PassageOp> = {
            let inner = self.inner.read();
            if !inner.sources.contains_key(source) {
                return Ok(0);
            }
            let held = held_annotation_ids(&inner.annotations);
            annotations
                .iter()
                .filter(|annotation| !held.contains(annotation.id.as_str()))
                .map(|annotation| PassageOp::Annotate {
                    source: source.to_string(),
                    annotation: annotation.clone(),
                })
                .collect()
        };
        if ops.is_empty() {
            return Ok(0);
        }
        self.make_room_below_backstop(&writer)?;
        self.append_and_apply_locked(&writer, &ops)?;
        Ok(ops.len())
    }

    /// How many of `ids` this store holds on no source outside
    /// `emptied` — what [`Self::merge_annotations`] would add once the
    /// `emptied` sources' annotations are dropped, for a dry run.
    pub(crate) fn unheld_annotation_ids<'a>(
        &self,
        ids: impl Iterator<Item = &'a str>,
        emptied: Option<&BTreeSet<String>>,
    ) -> usize {
        let inner = self.inner.read();
        let held: HashSet<&str> = inner
            .annotations
            .iter()
            .filter(|(source, _)| emptied.is_none_or(|emptied| !emptied.contains(*source)))
            .flat_map(|(_, annotations)| annotations)
            .map(|annotation| annotation.id.as_str())
            .collect();
        ids.filter(|id| !held.contains(id)).count()
    }

    pub(crate) fn unannotate(&self, id: &str) -> io::Result<Option<String>> {
        let writer = self.writer.lock();
        let Some(source) = self
            .inner
            .read()
            .annotations
            .iter()
            .find(|(_, list)| list.iter().any(|annotation| annotation.id == id))
            .map(|(source, _)| source.clone())
        else {
            return Ok(None);
        };
        let ops = [PassageOp::Unannotate {
            source: source.clone(),
            id: id.to_string(),
        }];
        self.append_and_apply_locked(&writer, &ops)?;
        Ok(Some(source))
    }

    pub(crate) fn annotations(&self, source: Option<&str>) -> Vec<AnnotationView> {
        let inner = self.inner.read();
        inner
            .annotations
            .iter()
            .filter(|(on, _)| source.is_none_or(|wanted| wanted == on.as_str()))
            .flat_map(|(on, list)| {
                let mut is_stale = staleness(inner.sources.get(on).map(Arc::as_ref));
                list.iter().map(move |annotation| AnnotationView {
                    source: on.clone(),
                    annotation: annotation.clone(),
                    stale: is_stale(annotation),
                })
            })
            .collect()
    }

    pub(crate) fn annotations_on(
        &self,
        source: &str,
        paragraph: Option<u32>,
        record: &PassageRecord,
    ) -> Vec<AnnotationView> {
        let inner = self.inner.read();
        let Some(list) = inner.annotations.get(source) else {
            return Vec::new();
        };
        let mut is_stale = staleness(Some(record));
        list.iter()
            .rev()
            .filter(|annotation| {
                paragraph.is_none() || annotation.paragraph.is_none_or(|on| Some(on) == paragraph)
            })
            .map(|annotation| AnnotationView {
                source: source.to_string(),
                annotation: annotation.clone(),
                stale: is_stale(annotation),
            })
            .collect()
    }

    fn is_past_backstop(&self) -> bool {
        let inner = self.inner.read();
        self.max_log_bytes > 0
            && inner.log_bytes >= self.max_log_bytes
            && inner.log_bytes >= 2 * inner.snapshot_bytes
    }

    fn compaction_failed_recently(&self) -> bool {
        self.inner
            .read()
            .compaction_failed_at
            .is_some_and(|failed_at| failed_at.elapsed() < COMPACTION_RETRY)
    }

    fn make_room_below_backstop(&self, writer: &MutexGuard<'_, ()>) -> io::Result<()> {
        if !self.is_past_backstop() {
            return Ok(());
        }
        if !self.compaction_failed_recently() {
            self.compact_or_warn(writer);
            if !self.is_past_backstop() {
                return Ok(());
            }
            self.inner.write().compaction_failed_at = Some(Instant::now());
        }
        Err(io::Error::other(format!(
            "the passage log is at {} bytes (cap {}) with compaction failing (retried at most \
             every {}s) — check disk space and the server log",
            self.pending_log_bytes(),
            self.max_log_bytes,
            COMPACTION_RETRY.as_secs()
        )))
    }

    fn compact_or_warn(&self, writer: &MutexGuard<'_, ()>) {
        if let Err(error) = self.compact_locked(writer) {
            tracing::warn!(
                "passage log at {} not compacted (will retry on a later write): {error}",
                self.log_path.display()
            );
        }
    }

    fn append_and_apply_locked(
        &self,
        writer: &MutexGuard<'_, ()>,
        ops: &[PassageOp],
    ) -> io::Result<AppliedCounts> {
        if let Some(unshipped_writes) = &self.unshipped_writes {
            unshipped_writes.record()?;
        }
        let first_seq = self.inner.read().next_seq;
        let appended = wal::append_batch(&self.log_path, first_seq, ops)?;
        let mut counts = AppliedCounts::default();
        let over_ratio = {
            let mut inner = self.inner.write();
            for op in ops {
                let (added, removed) = apply_to_annotations(&mut inner.annotations, op);
                inner.resident_bytes = inner.resident_bytes + added - removed;
                match op {
                    PassageOp::Store {
                        source,
                        text,
                        questions,
                        sections,
                        locators,
                        stored_at,
                        date,
                        tags,
                    } => {
                        let (record, drops) = PassageRecord::new(
                            Arc::from(text.as_str()),
                            questions.clone(),
                            sections.clone(),
                            locators.clone(),
                            SourceMeta {
                                stored_at: *stored_at,
                                date: *date,
                                tags: tags.clone(),
                            },
                        );
                        counts.questions_stored += record.questions.len();
                        counts.questions_dropped += drops.questions;
                        counts.sections_stored += record.sections.len();
                        counts.sections_dropped += drops.sections;
                        counts.locators_stored += record.locators.len();
                        counts.locators_dropped += drops.locators;
                        inner.resident_bytes += record_bytes(source, &record);
                        if let Some(previous) = inner.sources.insert(source.clone(), record) {
                            inner.resident_bytes -= record_bytes(source, &previous);
                        }
                    }
                    PassageOp::Retract { source, .. } => {
                        if let Some(previous) = inner.sources.remove(source) {
                            inner.resident_bytes -= record_bytes(source, &previous);
                        }
                    }
                    PassageOp::Annotate { .. } | PassageOp::Unannotate { .. } => {}
                }
            }
            inner.next_seq = first_seq + ops.len() as u64;
            inner.log_bytes += appended;
            inner.log_bytes > COMPACT_FLOOR_BYTES.max(COMPACT_RATIO * inner.snapshot_bytes)
        };
        if over_ratio {
            // The write itself is already durable; compaction is
            // housekeeping, and a failure must not turn a persisted
            // write into a client-facing error. A stuck compaction
            // shows up as unbounded log growth instead.
            self.compact_or_warn(writer);
        }
        Ok(counts)
    }

    /// Rewrites the snapshot from the current map and truncates the
    /// log if — and only if — no write landed while the bytes were in
    /// flight (the same watermark re-check `flush_entry` runs).
    ///
    /// Takes `writer` itself rather than assuming a caller already
    /// holds it: eviction calls this directly, with no
    /// `append_and_apply_locked` in between. Without the lock here,
    /// that direct call and a ratio-triggered compaction from a
    /// concurrent `store`/`retract` can both read a consistent
    /// `(sources, seen_seq)` snapshot and both reach `write_atomic` —
    /// but whichever lands SECOND wins on disk regardless of which
    /// one actually saw the newer state. If the first (newer) one to
    /// finish already truncated the log on its own, then-correct
    /// watermark check, the second (staler) one overwriting the
    /// snapshot afterward leaves the write it missed nowhere: not in
    /// the snapshot, not in the (already-emptied) log. An
    /// acknowledged, fsynced write vanishes silently — and eviction
    /// clearing `entry.passages` right after this call means the very
    /// next access reloads from disk and confirms the loss.
    pub(crate) fn compact(&self) -> io::Result<()> {
        let writer = self.writer.lock();
        self.compact_locked(&writer)
    }

    pub(crate) fn compact_pending_log(&self) {
        let writer = self.writer.lock();
        if self.pending_log_bytes() == 0
            || self.compaction_failed_recently()
            || self.large_snapshot_was_rewritten_recently()
        {
            return;
        }
        self.compact_or_warn(&writer);
        let mut inner = self.inner.write();
        if inner.log_bytes > 0 {
            inner.compaction_failed_at = Some(Instant::now());
        } else {
            inner.pending_log_compacted_at = Some(Instant::now());
        }
    }

    fn large_snapshot_was_rewritten_recently(&self) -> bool {
        let inner = self.inner.read();
        inner.snapshot_bytes > COMPACT_FLOOR_BYTES
            && inner
                .pending_log_compacted_at
                .is_some_and(|compacted_at| compacted_at.elapsed() < COMPACTION_RETRY)
    }

    /// [`Self::compact`] behind the write path's own worthwhile-test —
    /// pending log over `COMPACT_RATIO` × snapshot — but with a
    /// caller-supplied floor in place of [`COMPACT_FLOOR_BYTES`].
    /// That constant is tuned for a long-lived server, where eviction
    /// compacts anyway and 4 MiB of pending log is a trickle; a
    /// short-lived process (taguru-code's sync, issue #452) exits
    /// before either trigger can ever run, so across many runs the
    /// log ratchets toward the server floor unchecked. Returns
    /// whether a compaction ran.
    #[allow(dead_code)] // consumed by taguru-code's sync; the server's own triggers (write path, eviction) never need it
    pub(crate) fn compact_if_log_outgrew_snapshot(&self, floor_bytes: u64) -> io::Result<bool> {
        let writer = self.writer.lock();
        // Same lock order as the append path: `writer` first, then a
        // read of `inner` — holding `writer` pins both numbers (only
        // writers move them), so the test and the compaction it gates
        // cannot interleave with a concurrent store/retract.
        let worthwhile = {
            let inner = self.inner.read();
            inner.log_bytes > floor_bytes.max(COMPACT_RATIO * inner.snapshot_bytes)
        };
        if !worthwhile {
            return Ok(false);
        }
        self.compact_locked(&writer)?;
        Ok(true)
    }

    /// [`compact`]'s body, for a caller that already holds `writer` —
    /// `append_and_apply_locked` calls this instead of `compact()` so
    /// its own ratio-triggered compaction does not try to re-lock a
    /// `parking_lot::Mutex`, which is not reentrant.
    ///
    /// The serialize-and-write happens with no OTHER lock held: the
    /// map is `Arc<str>` handles, so the one consistent read is a
    /// cheap clone, and megabytes of text land on disk while readers
    /// proceed (writers wait behind `writer`, same as any mutator).
    fn compact_locked(&self, _writer: &MutexGuard<'_, ()>) -> io::Result<()> {
        let (sources, annotations, seen_seq) = {
            let inner = self.inner.read();
            (
                inner.sources.clone(),
                inner.annotations.clone(),
                inner.next_seq,
            )
        };
        #[cfg(test)]
        COMPACT_PAUSE_AFTER_READ.with(|cell| {
            if let Some(hook) = cell.borrow_mut().take() {
                hook();
            }
        });
        let bytes = snapshot_to_bytes(&sources, &annotations, seen_seq - 1);
        let written = crate::storage::write_atomic(&self.snapshot_path, &bytes);
        if written
            .as_ref()
            .err()
            .is_none_or(crate::storage::is_published_unsynced)
        {
            self.inner.write().snapshot_file_bytes = bytes.len() as u64;
        }
        written?;

        // The snapshot's rename is durable, so the legacy file's
        // contents live there now (any base it fed is baked in) and the
        // loader will never consult it again — retire it. Ordering is
        // the whole point: removing it BEFORE a durable snapshot exists
        // would strand the passages of a crash in between. A failed
        // unlink lingers harmlessly and retries next compaction.
        if let Err(error) = crate::storage::remove_persisted_file(&self.legacy_path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(
                "legacy passages at {} not retired (will retry): {error}",
                self.legacy_path.display()
            );
        }

        let mut inner = self.inner.write();
        inner.snapshot_bytes = bytes.len() as u64;
        inner.compactions += 1;
        inner.snapshot_bytes_written += bytes.len() as u64;
        if inner.next_seq == seen_seq {
            match wal::reset(&self.log_path) {
                Ok(()) => {
                    inner.log_bytes = 0;
                    inner.compaction_failed_at = None;
                }
                Err(error) => {
                    // Harmless: the fresh watermark makes every logged
                    // record replay-inert; the log is just longer than
                    // it needs to be until the next truncation lands.
                    // `reset` may have shrunk the file and failed only
                    // its sync: count what is there, not what was.
                    inner.log_bytes = wal::restat_len(&self.log_path, inner.log_bytes);
                    tracing::warn!(
                        "passage log at {} not truncated (harmless): {error}",
                        self.log_path.display()
                    );
                }
            }
        }
        Ok(())
    }

    /// Bytes of log the last compaction has not covered — the signal
    /// eviction uses to decide whether a best-effort compaction would
    /// save the next load a replay.
    pub(crate) fn pending_log_bytes(&self) -> u64 {
        self.inner.read().log_bytes
    }

    /// The snapshot's and the pending log's sizes from one consistent
    /// read: a compaction moves bytes from the second to the first.
    pub(crate) fn disk_bytes(&self) -> PassagesDiskBytes {
        let inner = self.inner.read();
        PassagesDiskBytes {
            snapshot: inner.snapshot_file_bytes,
            log: inner.log_bytes,
        }
    }

    /// The last log sequence this store handed out (0 = nothing ever
    /// logged) — the passage half of the `context` revision. Durable by
    /// construction: appends are log-first and compaction bakes it
    /// into the snapshot, so a reload always resumes the numbering.
    pub(crate) fn watermark(&self) -> u64 {
        self.inner.read().next_seq - 1
    }

    /// [`Self::watermark`], or `None` when a write or a compaction still
    /// holds the store at `deadline`.
    pub(crate) fn watermark_unless_busy(&self, deadline: Instant) -> Option<u64> {
        Some(self.inner.try_read_until(deadline)?.next_seq - 1)
    }

    pub(crate) fn get(&self, source: &str) -> Option<Arc<PassageRecord>> {
        self.inner.read().sources.get(source).cloned()
    }

    /// The registered source ids, ASCENDING — `sources` is a
    /// `BTreeMap`, so its keys come out sorted; callers paging by id
    /// (`list_sources`) rely on this rather than re-sorting per page.
    pub(crate) fn source_ids(&self) -> Vec<String> {
        self.inner.read().sources.keys().cloned().collect()
    }

    /// [`Self::source_ids`] with each source's metadata beside it, same
    /// ascending order — what `list_sources` renders its `entries`
    /// from, so the names and the metadata can never come from two
    /// different reads.
    pub(crate) fn source_entries(&self) -> Vec<(String, SourceMeta)> {
        self.inner
            .read()
            .sources
            .iter()
            .map(|(source, record)| (source.clone(), record.meta.clone()))
            .collect()
    }

    /// The pre-lane eligibility set of one filtered search (#167):
    /// which sources pass `filter`, and how many sources there are in
    /// total — the two numbers the search plan reports. One pass over
    /// the resident map under the read lock; text rides as `Arc`
    /// handles, so nothing is copied.
    pub(crate) fn eligible_sources(
        &self,
        filter: &SourceFilter,
    ) -> (std::collections::BTreeSet<String>, usize) {
        let inner = self.inner.read();
        let eligible = inner
            .sources
            .iter()
            .filter(|(_, record)| filter.matches(record))
            .map(|(source, _)| source.clone())
            .collect();
        (eligible, inner.sources.len())
    }

    /// Every passage as (source, record-handle) — the bulk reader's
    /// entrance. The lock is held for the clone only; text and spans
    /// ride out as `Arc` handles, never copies.
    pub(crate) fn snapshot(&self) -> Vec<(String, Arc<PassageRecord>)> {
        self.inner.read().passage_handles()
    }

    /// [`Self::snapshot`] plus every annotation, by source in write
    /// order, read under the one lock so the two cannot shear — the
    /// export's entrance.
    pub(crate) fn snapshot_with_annotations(&self) -> PassagesWithAnnotations {
        let inner = self.inner.read();
        (inner.passage_handles(), inner.annotations.clone())
    }

    /// Rough resident bytes, for the cache budget and the gauges.
    pub(crate) fn footprint(&self) -> usize {
        self.inner.read().resident_bytes
    }

    /// (compactions run, snapshot bytes they wrote) over this store's
    /// residency — the observability behind the linearity guarantee.
    /// Test-only until a metrics counter picks it up.
    #[cfg(test)]
    pub(crate) fn compaction_totals(&self) -> (u64, u64) {
        let inner = self.inner.read();
        (inner.compactions, inner.snapshot_bytes_written)
    }
}

// Test-only interleaving control for `PassageStore::compact_locked`:
// armed on a thread via `pause_next_compact_after_read`, it fires once
// — right after that thread's next `compact` captures its `(sources,
// seen_seq)` snapshot — then clears itself. Lets a test force a second,
// concurrent `compact`/`store` to run to completion in that gap,
// deterministically, rather than hoping a race window lands.
#[cfg(test)]
thread_local! {
    static COMPACT_PAUSE_AFTER_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn pause_next_compact_after_read(hook: impl FnOnce() + 'static) {
    COMPACT_PAUSE_AFTER_READ.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

/// The u32-offset bound `store()` enforces on the live path, re-checked
/// on what disk hands back. The WAL's records and the legacy sources
/// file are JSON with no inherent length bound; no live write can
/// produce an oversized text (`store()` refuses first), but a tampered
/// or corrupted file could, and it would otherwise sail into the
/// splitter's assert and panic the whole load. Corruption is this
/// module's `InvalidData` error, never a panic.
fn bounded_text(source: &str, text: String, origin: &str) -> io::Result<String> {
    if text.len() > u32::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "passage '{source}' from {origin} is {} bytes; passages are capped at 4 GiB",
                text.len()
            ),
        ));
    }
    Ok(text)
}

/// The legacy whole-file JSON map. Unreadable or absent means empty —
/// that file's historical contract, kept for the one load that
/// migrates it.
fn read_legacy(path: &Path) -> BTreeMap<String, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            tracing::warn!("ignoring unreadable legacy passages at {}", path.display());
            BTreeMap::new()
        }),
        Err(_) => BTreeMap::new(),
    }
}

/// What one resident record costs, for the running footprint: key,
/// text, spans, questions, sections, locators, and the per-entry
/// overhead constant.
pub(crate) fn record_bytes(source: &str, record: &PassageRecord) -> usize {
    source.len()
        + record.text.len()
        + record.paragraphs.len() * std::mem::size_of::<ParagraphSpan>()
        + record
            .questions
            .iter()
            .map(|(_, question)| question.len() + 8)
            .sum::<usize>()
        + record
            .sections
            .iter()
            .map(|(_, label)| label.len() + 8)
            .sum::<usize>()
        + record
            .locators
            .iter()
            .map(|(_, locator)| locator.kind.len() + locator.value.len() + 8)
            .sum::<usize>()
        + record
            .meta
            .tags
            .iter()
            .map(|tag| tag.len() + 8)
            .sum::<usize>()
        + 16 // the two optional epoch-second stamps
        + SOURCE_OVERHEAD
}

fn snapshot_to_bytes(
    sources: &BTreeMap<String, Arc<PassageRecord>>,
    annotations: &BTreeMap<String, Vec<Annotation>>,
    watermark: u64,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(if annotations.is_empty() {
        S6_SNAPSHOT_MAGIC
    } else {
        SNAPSHOT_MAGIC
    });
    out.extend_from_slice(&watermark.to_le_bytes());
    out.extend_from_slice(&(sources.len() as u32).to_le_bytes());
    // BTreeMap iterates sorted (and a record's questions/sections/
    // locators are sorted by paragraph at construction, its tags
    // sorted and deduped the same way): identical content is
    // byte-identical. Text, questions, sections, locators, and
    // metadata land on disk — spans are recomputed on load.
    for (source, record) in sources {
        write_chunk(&mut out, source.as_bytes());
        write_chunk(&mut out, record.text.as_bytes());
        out.extend_from_slice(&(record.questions.len() as u32).to_le_bytes());
        for (paragraph, question) in &record.questions {
            out.extend_from_slice(&paragraph.to_le_bytes());
            write_chunk(&mut out, question.as_bytes());
        }
        out.extend_from_slice(&(record.sections.len() as u32).to_le_bytes());
        for (paragraph, label) in &record.sections {
            out.extend_from_slice(&paragraph.to_le_bytes());
            write_chunk(&mut out, label.as_bytes());
        }
        write_opt_u64(&mut out, record.meta.stored_at);
        write_opt_u64(&mut out, record.meta.date);
        out.extend_from_slice(&(record.meta.tags.len() as u32).to_le_bytes());
        for tag in &record.meta.tags {
            write_chunk(&mut out, tag.as_bytes());
        }
        // Locators land last, after the metadata block — S5 and older
        // snapshots simply end before this point.
        out.extend_from_slice(&(record.locators.len() as u32).to_le_bytes());
        for (paragraph, locator) in &record.locators {
            out.extend_from_slice(&paragraph.to_le_bytes());
            write_chunk(&mut out, locator.kind.as_bytes());
            write_chunk(&mut out, locator.value.as_bytes());
        }
    }
    if !annotations.is_empty() {
        out.extend_from_slice(&(annotations.len() as u32).to_le_bytes());
    }
    for (source, list) in annotations {
        write_chunk(&mut out, source.as_bytes());
        out.extend_from_slice(&(list.len() as u32).to_le_bytes());
        for annotation in list {
            write_chunk(&mut out, annotation.id.as_bytes());
            write_opt_u64(&mut out, annotation.paragraph.map(u64::from));
            write_chunk(&mut out, annotation.body.as_bytes());
            write_chunk(&mut out, annotation.text_sha256.as_bytes());
            out.extend_from_slice(&annotation.created_at.to_le_bytes());
            match &annotation.author {
                Some(author) => {
                    out.push(1);
                    write_chunk(&mut out, author.as_bytes());
                }
                None => out.push(0),
            }
        }
    }
    // The CRC-32C footer, same discipline as the context image: the
    // snapshot holds acknowledged passages with no other copy, and
    // structural parsing alone cannot tell bit-rot from truth.
    let crc = crate::crc32c::crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

pub(crate) fn snapshot_watermark(bytes: &[u8]) -> Option<u64> {
    snapshot_from_bytes(bytes).map(|(_, _, watermark)| watermark)
}

pub(crate) fn watermark_in_header(snapshot: &[u8]) -> Option<u64> {
    let (magic, rest) = snapshot.split_at_checked(8)?;
    blocks_after(magic)?;
    read_u64(rest, &mut 0)
}

fn blocks_after(magic: &[u8]) -> Option<(bool, bool, bool, bool, bool)> {
    if magic == SNAPSHOT_MAGIC || magic == S6_SNAPSHOT_MAGIC {
        Some((true, true, true, true, true))
    } else if magic == S5_SNAPSHOT_MAGIC {
        Some((true, true, true, false, true))
    } else if magic == S4_SNAPSHOT_MAGIC {
        Some((true, true, false, false, true))
    } else if magic == S3_SNAPSHOT_MAGIC {
        Some((true, true, false, false, false))
    } else if magic == S2_SNAPSHOT_MAGIC {
        Some((true, false, false, false, false))
    } else if magic == LEGACY_SNAPSHOT_MAGIC {
        Some((false, false, false, false, false))
    } else {
        None
    }
}

#[allow(clippy::type_complexity)]
fn snapshot_from_bytes(
    bytes: &[u8],
) -> Option<(
    BTreeMap<String, Arc<PassageRecord>>,
    BTreeMap<String, Vec<Annotation>>,
    u64,
)> {
    let mut pos = 0usize;
    let magic = bytes.get(..8)?;
    // TAGURUS1 predates questions and sections; TAGURUS2 predates only
    // sections; TAGURUS3 predates the checksum footer; TAGURUS4
    // predates the source metadata block; TAGURUS5 predates the
    // locator block; TAGURUS6 predates the annotation block. Each older
    // layout is the newest one minus its trailing pieces, so one parser
    // reads all seven.
    let annotations_on_disk = magic == SNAPSHOT_MAGIC;
    let (questions_on_disk, sections_on_disk, meta_on_disk, locators_on_disk, checksummed) =
        blocks_after(magic)?;
    // Verify before trusting anything past the magic: pre-checksum
    // generations can only be parsed, the current one is proven the
    // bytes that were written.
    let bytes = if checksummed {
        let body_len = bytes.len().checked_sub(4)?;
        let (body, footer) = bytes.split_at(body_len);
        let stored = u32::from_le_bytes(footer.try_into().ok()?);
        (crate::crc32c::crc32c(body) == stored).then_some(body)?
    } else {
        bytes
    };
    take(bytes, &mut pos, 8)?;
    let watermark = read_u64(bytes, &mut pos)?;
    let count = read_u32(bytes, &mut pos)? as usize;
    let mut sources = BTreeMap::new();
    for _ in 0..count {
        let source = String::from_utf8(read_chunk(bytes, &mut pos)?.to_vec()).ok()?;
        let text = std::str::from_utf8(read_chunk(bytes, &mut pos)?)
            .ok()?
            .to_string();
        let mut questions = Vec::new();
        if questions_on_disk {
            let question_count = read_u32(bytes, &mut pos)? as usize;
            for _ in 0..question_count {
                let paragraph = read_u32(bytes, &mut pos)?;
                let question = String::from_utf8(read_chunk(bytes, &mut pos)?.to_vec()).ok()?;
                questions.push((paragraph, question));
            }
        }
        let mut sections = Vec::new();
        if sections_on_disk {
            let section_count = read_u32(bytes, &mut pos)? as usize;
            for _ in 0..section_count {
                let paragraph = read_u32(bytes, &mut pos)?;
                let label = String::from_utf8(read_chunk(bytes, &mut pos)?.to_vec()).ok()?;
                sections.push((paragraph, label));
            }
        }
        let mut meta = SourceMeta::default();
        if meta_on_disk {
            meta.stored_at = read_opt_u64(bytes, &mut pos)?;
            meta.date = read_opt_u64(bytes, &mut pos)?;
            let tag_count = read_u32(bytes, &mut pos)? as usize;
            for _ in 0..tag_count {
                let tag = String::from_utf8(read_chunk(bytes, &mut pos)?.to_vec()).ok()?;
                meta.tags.push(tag);
            }
        }
        let mut locators = Vec::new();
        if locators_on_disk {
            let locator_count = read_u32(bytes, &mut pos)? as usize;
            for _ in 0..locator_count {
                let paragraph = read_u32(bytes, &mut pos)?;
                let kind = String::from_utf8(read_chunk(bytes, &mut pos)?.to_vec()).ok()?;
                let value = String::from_utf8(read_chunk(bytes, &mut pos)?.to_vec()).ok()?;
                locators.push((paragraph, Locator { kind, value }));
            }
        }
        sources.insert(
            source,
            PassageRecord::new(Arc::from(text), questions, sections, locators, meta).0,
        );
    }
    let mut annotations = BTreeMap::new();
    if annotations_on_disk {
        let source_count = read_u32(bytes, &mut pos)? as usize;
        for _ in 0..source_count {
            let source = read_string(bytes, &mut pos)?;
            let annotation_count = read_u32(bytes, &mut pos)? as usize;
            let mut list = Vec::new();
            for _ in 0..annotation_count {
                let id = read_string(bytes, &mut pos)?;
                let paragraph = match read_opt_u64(bytes, &mut pos)? {
                    Some(paragraph) => Some(u32::try_from(paragraph).ok()?),
                    None => None,
                };
                let body = read_string(bytes, &mut pos)?;
                let text_sha256 = read_string(bytes, &mut pos)?;
                let created_at = read_u64(bytes, &mut pos)?;
                let author = match take(bytes, &mut pos, 1)?[0] {
                    0 => None,
                    1 => Some(read_string(bytes, &mut pos)?),
                    _ => return None,
                };
                list.push(Annotation {
                    id,
                    paragraph,
                    body,
                    text_sha256,
                    created_at,
                    author,
                });
            }
            annotations.insert(source, list);
        }
    }
    (pos == bytes.len()).then_some((sources, annotations, watermark))
}

fn read_string(bytes: &[u8], pos: &mut usize) -> Option<String> {
    String::from_utf8(read_chunk(bytes, pos)?.to_vec()).ok()
}

fn write_chunk(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// One optional epoch stamp: a presence byte, then the value when
/// present — 0 is a legal epoch second, so no sentinel could stand in
/// for absence.
fn write_opt_u64(out: &mut Vec<u8>, value: Option<u64>) {
    match value {
        Some(value) => {
            out.push(1);
            out.extend_from_slice(&value.to_le_bytes());
        }
        None => out.push(0),
    }
}

fn read_opt_u64(bytes: &[u8], pos: &mut usize) -> Option<Option<u64>> {
    let flag = take(bytes, pos, 1)?[0];
    match flag {
        0 => Some(None),
        1 => Some(Some(read_u64(bytes, pos)?)),
        _ => None,
    }
}

fn read_chunk<'b>(bytes: &'b [u8], pos: &mut usize) -> Option<&'b [u8]> {
    let len = read_u32(bytes, pos)? as usize;
    take(bytes, pos, len)
}

/// Consumes `len` bytes at `*pos`, `checked_add`ed like every other
/// arena/section reader in this codebase (`embedding`'s `take`,
/// `context::image`'s `checked_arena_str`/`Reader::take`) — `len`
/// comes straight off the wire (a parsed `u32`), so it must never be
/// added to `*pos` unchecked.
fn take<'b>(bytes: &'b [u8], pos: &mut usize, len: usize) -> Option<&'b [u8]> {
    let end = pos.checked_add(len)?;
    let slice = bytes.get(*pos..end)?;
    *pos = end;
    Some(slice)
}

fn read_u32(bytes: &[u8], pos: &mut usize) -> Option<u32> {
    Some(u32::from_le_bytes(take(bytes, pos, 4)?.try_into().ok()?))
}

fn read_u64(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    Some(u64::from_le_bytes(take(bytes, pos, 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("taguru-passages-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn open(dir: &Path) -> PassageStore {
        open_capped(dir, 0)
    }

    fn open_capped(dir: &Path, max_log_bytes: usize) -> PassageStore {
        PassageStore::load(
            dir.join("t.passages.bin"),
            &dir.join("t.sources.json"),
            dir.join("t.passages.wal.jsonl"),
            max_log_bytes,
            true,
        )
        .unwrap()
        .0
    }

    fn batch(entries: &[(&str, &str)]) -> BTreeMap<String, PassageSubmission> {
        entries
            .iter()
            .map(|&(source, text)| (source.to_string(), PassageSubmission::plain(text)))
            .collect()
    }

    /// [`batch`] with `stored_at` pinned, so two stores of the same
    /// entries append byte-identical WAL records (#867): `store()`
    /// stamps `now_epoch_secs()` into an unpinned submission, and the
    /// record's trailing `"crc":N` is a decimal of variable width, so
    /// a probe measured in one second and a store made in the next can
    /// differ by a byte — exactly the byte the threshold tests below
    /// land on.
    fn pinned_batch(entries: &[(&str, &str)]) -> BTreeMap<String, PassageSubmission> {
        let mut submissions = batch(entries);
        for submission in submissions.values_mut() {
            submission.meta.stored_at = Some(1_700_000_000);
        }
        submissions
    }

    /// The stored text behind a source, for assertions.
    fn text(store: &PassageStore, source: &str) -> Option<String> {
        store.get(source).map(|record| record.text.to_string())
    }

    #[test]
    fn passage_store_upsert_is_idempotent_last_write_wins() {
        let dir = scratch_dir("upsert");
        let store = open(&dir);
        assert_eq!(
            store.store(batch(&[("第1段落", "旧版")])).unwrap().stored,
            1
        );
        assert_eq!(
            store
                .store(batch(&[("第1段落", "新版"), ("第2段落", "追加")]))
                .unwrap()
                .stored,
            2,
            "the return value counts the batch, not just new keys"
        );
        assert_eq!(text(&store, "第1段落").as_deref(), Some("新版"));
        assert_eq!(text(&store, "第2段落").as_deref(), Some("追加"));
        assert_eq!(store.source_ids(), vec!["第1段落", "第2段落"]);
    }

    #[test]
    fn resident_bytes_tracks_upsert_and_retract_exactly_not_cumulatively() {
        // A stale `+=`/`-=` (e.g. mutated to `*=` or dropped) would
        // leave the running total either accumulating the replaced
        // record's bytes or never shrinking on retract — footprint()
        // is checked against record_bytes() of the CURRENT record
        // after every step, not just watched for non-zero.
        let dir = scratch_dir("resident-bytes-accounting");
        let store = open(&dir);

        store.store(batch(&[("s1", "short")])).unwrap();
        let s1_short = record_bytes("s1", &store.get("s1").unwrap());
        assert_eq!(store.footprint(), s1_short);

        // Upsert with a longer text: if the old record's bytes were
        // not subtracted first, this would double-count instead of
        // replacing.
        store
            .store(batch(&[("s1", "a much longer replacement passage")]))
            .unwrap();
        let s1_long = record_bytes("s1", &store.get("s1").unwrap());
        assert_ne!(s1_short, s1_long, "the two texts must differ in cost");
        assert_eq!(store.footprint(), s1_long);

        store.store(batch(&[("s2", "another one")])).unwrap();
        let s2 = record_bytes("s2", &store.get("s2").unwrap());
        assert_eq!(store.footprint(), s1_long + s2);

        store.retract("s1").unwrap();
        assert_eq!(store.footprint(), s2);

        store.retract("s2").unwrap();
        assert_eq!(store.footprint(), 0);
    }

    #[test]
    fn passage_store_retract_removes_and_is_a_noop_if_the_source_is_absent() {
        let dir = scratch_dir("retract");
        let store = open(&dir);
        store.store(batch(&[("a", "text")])).unwrap();
        assert!(store.retract("a").unwrap().passage);
        assert!(store.get("a").is_none());
        assert!(
            !store.retract("a").unwrap().passage,
            "absent means false, not an error"
        );
        assert!(!store.retract("never-stored").unwrap().passage);
    }

    #[test]
    fn a_crash_between_a_wal_append_and_compaction_replays_correctly_on_restart() {
        let dir = scratch_dir("replay");
        {
            let store = open(&dir);
            store
                .store(batch(&[("a", "первый"), ("b", "第二")]))
                .unwrap();
            store.retract("a").unwrap();
            // Dropped without any compaction — everything lives in the
            // log alone, exactly the state a crash leaves behind.
            assert!(!dir.join("t.passages.bin").exists());
        }
        let reborn = open(&dir);
        assert!(reborn.get("a").is_none());
        assert_eq!(text(&reborn, "b").as_deref(), Some("第二"));
    }

    #[test]
    fn compaction_truncates_the_log_and_a_reload_reads_the_snapshot() {
        let dir = scratch_dir("compact");
        {
            let store = open(&dir);
            store
                .store(batch(&[("a", "本文A"), ("b", "本文B")]))
                .unwrap();
            store.compact().unwrap();
            assert_eq!(
                fs::metadata(dir.join("t.passages.wal.jsonl"))
                    .unwrap()
                    .len(),
                0,
                "the covered log truncates"
            );
            // Writes after the compaction land in the log again.
            store.store(batch(&[("c", "本文C")])).unwrap();
        }
        let reborn = open(&dir);
        assert_eq!(text(&reborn, "a").as_deref(), Some("本文A"));
        assert_eq!(text(&reborn, "b").as_deref(), Some("本文B"));
        assert_eq!(text(&reborn, "c").as_deref(), Some("本文C"));
    }

    /// The short-lived-host trigger (issue #452): under the floor
    /// nothing runs, over the floor the log folds and truncates, and
    /// once a snapshot exists the log must also outgrow it — the same
    /// ratio the write path's own trigger uses.
    #[test]
    fn threshold_compaction_runs_only_past_the_floor_and_the_snapshot() {
        let dir = scratch_dir("threshold");
        let store = open(&dir);
        // Big enough that the snapshot it folds into dwarfs the one
        // trickle line appended at the end — the ratio assertion
        // below compares the two.
        let body = "本文".repeat(500);
        store.store(batch(&[("a", &body)])).unwrap();
        let pending = store.pending_log_bytes();
        assert!(pending > 0);
        assert!(
            !store.compact_if_log_outgrew_snapshot(pending).unwrap(),
            "at or under the floor is not worthwhile"
        );
        assert!(
            !dir.join("t.passages.bin").exists(),
            "a declined compaction must write nothing"
        );

        assert!(store.compact_if_log_outgrew_snapshot(pending - 1).unwrap());
        assert_eq!(
            fs::metadata(dir.join("t.passages.wal.jsonl"))
                .unwrap()
                .len(),
            0,
            "the covered log truncates"
        );

        // A fresh trickle is over this tiny floor but far under the
        // snapshot: the ratio half of the test must hold it back.
        store.store(batch(&[("b", "x")])).unwrap();
        assert!(store.pending_log_bytes() > 0);
        assert!(
            !store.compact_if_log_outgrew_snapshot(0).unwrap(),
            "the log must outgrow the snapshot, not just the floor"
        );
    }

    /// A regression for a stale-snapshot race in `compact`. Before the
    /// fix, `compact` took no lock of its own — it trusted every caller
    /// to already hold `writer`, true for the ratio-triggered call
    /// inside `append_and_apply_locked` but false for eviction's direct
    /// `store.compact()` (`AppState::evict_entry`, taken straight off
    /// `entry.passages` with no `writer` lock in sight). Two uncoordinated
    /// `compact` calls could then interleave: one (the "fresh" one below)
    /// reads a `(sources, seen_seq)` snapshot that already includes a new
    /// write, finishes first, and correctly truncates the log now that
    /// the write is safely captured in its snapshot; the other (the
    /// "stale" one) had read an OLDER snapshot, missing that write, and
    /// finishes second — overwriting the fresh, correct snapshot with its
    /// stale one. The write "stale" never saw is now nowhere: not in the
    /// snapshot it just wrote, not in the log ("fresh" already truncated
    /// it, correctly from "fresh"'s own vantage).
    ///
    /// Rather than hope two racing threads happen to land in that
    /// interleaving, [`pause_next_compact_after_read`] pins "stale" right
    /// after it captures its snapshot — before the write below exists —
    /// and holds it there until "fresh" (which does that write, then
    /// compacts) has had every chance to run. Fixed, "fresh" cannot even
    /// start its own `store` until "stale" — which now takes `writer`
    /// before pausing — releases it, so the sleep just elapses with
    /// "fresh" blocked; unfixed, "stale" holds nothing, so "fresh" races
    /// ahead and finishes well within it.
    #[test]
    fn a_paused_compact_never_overwrites_a_write_a_racing_compact_already_persisted() {
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let dir = scratch_dir("compact-race");
        let store = Arc::new(open(&dir));
        store.store(batch(&[("seed", "seed text")])).unwrap();

        let (paused_tx, paused_rx) = mpsc::channel::<()>();
        let (resume_tx, resume_rx) = mpsc::channel::<()>();

        // Mirrors eviction's direct, once-unlocked `compact()` call:
        // pauses right after reading `(sources, seen_seq)` — before
        // "late" below exists — and does not write that now-stale
        // snapshot until told to.
        let stale = {
            let store = Arc::clone(&store);
            thread::spawn(move || {
                pause_next_compact_after_read(move || {
                    paused_tx.send(()).unwrap();
                    resume_rx.recv().unwrap();
                });
                store.compact()
            })
        };
        paused_rx.recv().unwrap();

        // Mirrors a ratio-triggered compact from a concurrent `store`/
        // `retract`: stores "late", then compacts, seeing it and — no
        // further write having landed since — truncating the log.
        let fresh = {
            let store = Arc::clone(&store);
            thread::spawn(move || {
                store
                    .store(batch(&[(
                        "late",
                        "landed and was compacted while the stale compact was paused",
                    )]))
                    .unwrap();
                store.compact()
            })
        };
        // Ample time for `fresh` to fully finish on the unfixed code,
        // where it races `stale` freely; on the fixed code it simply
        // blocks on `writer` for the same span, since `stale` holds it
        // throughout the pause.
        thread::sleep(Duration::from_millis(300));

        resume_tx.send(()).unwrap();
        stale.join().unwrap().unwrap();
        fresh.join().unwrap().unwrap();

        drop(store);
        let reloaded = open(&dir);
        assert_eq!(text(&reloaded, "seed").as_deref(), Some("seed text"));
        assert_eq!(
            text(&reloaded, "late").as_deref(),
            Some("landed and was compacted while the stale compact was paused"),
            "a write a concurrent compact already read, persisted, and \
             truncated the log for must survive a stale compact's later overwrite"
        );
    }

    #[test]
    fn storing_thousands_of_small_sources_touches_the_snapshot_file_a_bounded_number_of_times_not_once_per_call()
     {
        let dir = scratch_dir("small");
        let store = open(&dir);
        for i in 0..2000 {
            store
                .store(batch(&[(
                    format!("doc-{i}").as_str(),
                    "ひと言だけの短い本文。",
                )]))
                .unwrap();
        }
        let (compactions, _) = store.compaction_totals();
        assert_eq!(
            compactions, 0,
            "2000 small stores stay under the floor — the old design \
             rewrote the whole file 2000 times"
        );
        assert!(!dir.join("t.passages.bin").exists());
        assert_eq!(store.source_ids().len(), 2000);
    }

    #[test]
    fn compacting_many_large_passages_keeps_total_rewritten_bytes_linear_in_total_stored_bytes() {
        let dir = scratch_dir("linear");
        let store = open(&dir);
        // Enough volume to force several compactions: 32 sources of
        // 1 MiB against a 4 MiB floor with RATIO=1.
        let text = "あ".repeat(1024 * 1024 / 3);
        let mut total_stored = 0u64;
        for i in 0..32 {
            store
                .store(batch(&[(format!("doc-{i}").as_str(), text.as_str())]))
                .unwrap();
            total_stored += text.len() as u64;
        }
        let (compactions, rewritten) = store.compaction_totals();
        assert!(
            compactions >= 2,
            "the test must provoke repeated compactions to prove anything \
             (got {compactions})"
        );
        // Geometric amortization: with RATIO=1 the rewrite series is
        // bounded by ~2× total; 4× leaves headroom for framing bytes.
        // A fixed-threshold trigger fails this with Θ(N²/K) rewrites.
        assert!(
            rewritten <= 4 * total_stored,
            "compaction rewrote {rewritten} bytes for {total_stored} stored — quadratic?"
        );
    }

    #[test]
    fn legacy_sources_json_is_the_base_and_the_log_replays_on_top_of_it() {
        let dir = scratch_dir("legacy");
        let legacy: BTreeMap<&str, &str> = [("old", "旧ファイルの本文"), ("both", "旧版")]
            .into_iter()
            .collect();
        fs::write(
            dir.join("t.sources.json"),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        )
        .unwrap();
        {
            let store = open(&dir);
            assert_eq!(text(&store, "old").as_deref(), Some("旧ファイルの本文"));
            store
                .store(batch(&[("both", "新版"), ("new", "追記")]))
                .unwrap();
        }
        // A crash here leaves the legacy base plus a pending log; the
        // reload replays the log over the legacy base, watermark 0.
        let reborn = open(&dir);
        assert_eq!(text(&reborn, "old").as_deref(), Some("旧ファイルの本文"));
        assert_eq!(text(&reborn, "both").as_deref(), Some("新版"));
        assert_eq!(text(&reborn, "new").as_deref(), Some("追記"));
    }

    #[test]
    fn legacy_sources_json_is_retired_only_after_the_first_compaction_succeeds() {
        let dir = scratch_dir("legacy-retire");
        let legacy_path = dir.join("t.sources.json");
        let legacy: BTreeMap<&str, &str> = [("old", "旧本文")].into_iter().collect();
        fs::write(&legacy_path, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();

        let store = open(&dir);
        store.store(batch(&[("new", "新本文")])).unwrap();
        assert!(
            legacy_path.exists(),
            "before any compaction the legacy file IS the base — removing \
             it early would strand its passages across a crash"
        );

        store.compact().unwrap();
        assert!(
            !legacy_path.exists(),
            "a durable snapshot carries the legacy contents; the old file retires"
        );
        drop(store);
        let reborn = open(&dir);
        assert_eq!(text(&reborn, "old").as_deref(), Some("旧本文"));
        assert_eq!(text(&reborn, "new").as_deref(), Some("新本文"));
    }

    #[test]
    fn passage_record_keeps_questions_validated_and_sorted_by_paragraph() {
        let dir = scratch_dir("questions");
        {
            let store = open(&dir);
            let mut passages = BTreeMap::new();
            passages.insert(
                "doc".to_string(),
                PassageSubmission {
                    text: "一つ目。\n\n二つ目。".to_string(),
                    questions: vec![
                        (1, "二番目は何?".to_string()),
                        (0, "最初は何?".to_string()),
                        (9, "存在しない段落への質問?".to_string()),
                    ],
                    sections: Vec::new(),
                    locators: Vec::new(),
                    meta: SourceMeta::default(),
                },
            );
            let outcome = store.store(passages).unwrap();
            assert_eq!(
                (
                    outcome.stored,
                    outcome.questions_stored,
                    outcome.questions_dropped
                ),
                (1, 2, 1),
                "the out-of-range question drops without failing its passage"
            );
            let record = store.get("doc").unwrap();
            assert_eq!(
                record.questions,
                vec![(0, "最初は何?".to_string()), (1, "二番目は何?".to_string())]
            );
        }
        // Questions are acknowledged writes: the log replays them.
        let reborn = open(&dir);
        assert_eq!(reborn.get("doc").unwrap().questions.len(), 2);
    }

    #[test]
    fn passage_record_keeps_sections_validated_and_sorted_by_start() {
        let (record, drops) = PassageRecord::new(
            Arc::from("一つ目。\n\n二つ目。"),
            Vec::new(),
            vec![
                (1, "後編".to_string()),
                (0, "前編".to_string()),
                (9, "存在しない段落への見出し".to_string()),
            ],
            Vec::new(),
            SourceMeta::default(),
        );
        assert_eq!(
            record.sections,
            vec![(0, "前編".to_string()), (1, "後編".to_string())],
            "the out-of-range section drops and the rest sort by paragraph"
        );
        assert_eq!(drops.sections, 1);
    }

    #[test]
    fn passage_record_keeps_locators_validated_and_sorted_by_paragraph() {
        let (record, drops) = PassageRecord::new(
            Arc::from("一つ目。\n\n二つ目。"),
            Vec::new(),
            Vec::new(),
            vec![
                (
                    1,
                    Locator {
                        kind: "page".to_string(),
                        value: "2".to_string(),
                    },
                ),
                (
                    0,
                    Locator {
                        kind: "page".to_string(),
                        value: "1".to_string(),
                    },
                ),
                (
                    9,
                    Locator {
                        kind: "page".to_string(),
                        value: "存在しない段落".to_string(),
                    },
                ),
            ],
            SourceMeta::default(),
        );
        assert_eq!(
            record.locators,
            vec![
                (
                    0,
                    Locator {
                        kind: "page".to_string(),
                        value: "1".to_string()
                    }
                ),
                (
                    1,
                    Locator {
                        kind: "page".to_string(),
                        value: "2".to_string()
                    }
                ),
            ],
            "the out-of-range locator drops and the rest sort by paragraph"
        );
        assert_eq!(drops.locators, 1);
    }

    #[test]
    fn passage_record_collapses_a_paragraph_claimed_by_more_than_one_section() {
        let sections = vec![
            (1, "前編".to_string()),
            (1, "後編".to_string()),
            (9, "存在しない段落への見出し".to_string()),
        ];
        let (record, drops) = PassageRecord::new(
            Arc::from("一つ目。\n\n二つ目。"),
            Vec::new(),
            sections.clone(),
            Vec::new(),
            SourceMeta::default(),
        );
        assert_eq!(
            record.sections,
            vec![(1, "後編".to_string())],
            "the earlier marker for a paragraph that has a later one is dropped, \
             not kept alongside it — only one label can ever govern a paragraph"
        );
        assert_eq!(
            drops.sections, 2,
            "one out-of-range plus one shadowed by a later marker for the same paragraph"
        );
        assert_eq!(
            record.section_for(1),
            Some("後編"),
            "the surviving marker is the one section_for already resolved to"
        );
        assert_eq!(
            preview_drops(2, &[], &sections, &[]).1,
            drops.sections,
            "preview must count the same drops apply does"
        );
    }

    #[test]
    fn passage_record_collapses_a_paragraph_claimed_by_more_than_one_locator() {
        let locators = vec![
            (
                1,
                Locator {
                    kind: "page".to_string(),
                    value: "前".to_string(),
                },
            ),
            (
                1,
                Locator {
                    kind: "page".to_string(),
                    value: "後".to_string(),
                },
            ),
            (
                9,
                Locator {
                    kind: "page".to_string(),
                    value: "存在しない段落".to_string(),
                },
            ),
        ];
        let (record, drops) = PassageRecord::new(
            Arc::from("一つ目。\n\n二つ目。"),
            Vec::new(),
            Vec::new(),
            locators.clone(),
            SourceMeta::default(),
        );
        assert_eq!(
            record.locators,
            vec![(
                1,
                Locator {
                    kind: "page".to_string(),
                    value: "後".to_string()
                }
            )],
            "the earlier locator for a paragraph that has a later one is dropped, \
             not kept alongside it — only one locator can ever name a paragraph"
        );
        assert_eq!(
            drops.locators, 2,
            "one out-of-range plus one shadowed by a later locator for the same paragraph"
        );
        assert_eq!(
            record.locator_for(1),
            Some(&Locator {
                kind: "page".to_string(),
                value: "後".to_string()
            }),
            "the surviving marker is the one locator_for already resolved to"
        );
        assert_eq!(
            preview_drops(2, &[], &[], &locators).2,
            drops.locators,
            "preview must count the same drops apply does"
        );
    }

    /// Unlike `section_for`, `locator_for` does not walk back to a
    /// nearest-preceding marker — a locator names exactly the
    /// paragraph it was recorded for, and only that one (ADR 0007
    /// §7.2).
    #[test]
    fn locator_for_never_extends_to_the_next_paragraph_unlike_section_for() {
        let (record, _drops) = PassageRecord::new(
            Arc::from("一つ目。\n\n二つ目。\n\n三つ目。"),
            Vec::new(),
            vec![(0, "前編".to_string())],
            vec![(
                0,
                Locator {
                    kind: "page".to_string(),
                    value: "1".to_string(),
                },
            )],
            SourceMeta::default(),
        );
        // section_for extends the paragraph-0 marker through paragraph 2.
        assert_eq!(record.section_for(2), Some("前編"));
        // locator_for does not: paragraphs 1 and 2 carry no locator of
        // their own.
        assert_eq!(record.locator_for(0).map(|l| l.value.as_str()), Some("1"));
        assert_eq!(record.locator_for(1), None);
        assert_eq!(record.locator_for(2), None);
        // Out of range is still None, same as section_for.
        assert_eq!(record.locator_for(99), None);
    }

    #[test]
    fn a_passage_store_accepts_sections_and_reports_the_bookkeeping() {
        let dir = scratch_dir("sections-store");
        {
            let store = open(&dir);
            let mut passages = BTreeMap::new();
            passages.insert(
                "doc".to_string(),
                PassageSubmission {
                    text: "導入。\n\n本編。".to_string(),
                    questions: Vec::new(),
                    sections: vec![
                        (1, "本編".to_string()),
                        (9, "存在しない段落への見出し".to_string()),
                    ],
                    locators: Vec::new(),
                    meta: SourceMeta::default(),
                },
            );
            let outcome = store.store(passages).unwrap();
            assert_eq!(
                (
                    outcome.stored,
                    outcome.sections_stored,
                    outcome.sections_dropped
                ),
                (1, 1, 1),
                "the out-of-range section drops without failing its passage"
            );
            let record = store.get("doc").unwrap();
            assert_eq!(record.sections, vec![(1, "本編".to_string())]);
        }
        // Sections are acknowledged writes: the log replays them.
        let reborn = open(&dir);
        assert_eq!(
            reborn.get("doc").unwrap().sections,
            vec![(1, "本編".to_string())]
        );
    }

    #[test]
    fn a_stored_section_survives_a_restart_via_wal_replay() {
        // Constructs the WAL op directly rather than through
        // `store()` — the same shape `registry.rs`'s generation tests
        // use to drive `PassageOp` without a live store, exercising
        // `load()`'s replay path on its own.
        let dir = scratch_dir("sections-wal");
        let log_path = dir.join("t.passages.wal.jsonl");
        wal::append_batch(
            &log_path,
            1,
            &[PassageOp::Store {
                source: "doc".to_string(),
                text: "導入。\n\n本編。".to_string(),
                questions: Vec::new(),
                sections: vec![(1, "本編".to_string())],
                locators: Vec::new(),
                stored_at: None,
                date: None,
                tags: Vec::new(),
            }],
        )
        .unwrap();
        let store = PassageStore::load(
            dir.join("t.passages.bin"),
            &dir.join("t.sources.json"),
            log_path,
            0,
            true,
        )
        .unwrap()
        .0;
        assert_eq!(
            store.get("doc").unwrap().sections,
            vec![(1, "本編".to_string())]
        );
    }

    #[test]
    fn a_passage_store_accepts_locators_and_reports_the_bookkeeping() {
        let dir = scratch_dir("locators-store");
        {
            let store = open(&dir);
            let mut passages = BTreeMap::new();
            passages.insert(
                "doc".to_string(),
                PassageSubmission {
                    text: "導入。\n\n本編。".to_string(),
                    questions: Vec::new(),
                    sections: Vec::new(),
                    locators: vec![
                        (
                            1,
                            Locator {
                                kind: "page".to_string(),
                                value: "12".to_string(),
                            },
                        ),
                        (
                            9,
                            Locator {
                                kind: "page".to_string(),
                                value: "存在しない段落".to_string(),
                            },
                        ),
                    ],
                    meta: SourceMeta::default(),
                },
            );
            let outcome = store.store(passages).unwrap();
            assert_eq!(
                (
                    outcome.stored,
                    outcome.locators_stored,
                    outcome.locators_dropped
                ),
                (1, 1, 1),
                "the out-of-range locator drops without failing its passage"
            );
            let record = store.get("doc").unwrap();
            assert_eq!(
                record.locators,
                vec![(
                    1,
                    Locator {
                        kind: "page".to_string(),
                        value: "12".to_string(),
                    },
                )]
            );
        }
        // Locators are acknowledged writes: the log replays them.
        let reborn = open(&dir);
        assert_eq!(
            reborn.get("doc").unwrap().locators,
            vec![(
                1,
                Locator {
                    kind: "page".to_string(),
                    value: "12".to_string(),
                },
            )]
        );
    }

    #[test]
    fn a_stored_locator_survives_a_restart_via_wal_replay() {
        // Constructs the WAL op directly rather than through
        // `store()` — the same shape `registry.rs`'s generation tests
        // use to drive `PassageOp` without a live store, exercising
        // `load()`'s replay path on its own.
        let dir = scratch_dir("locators-wal");
        let log_path = dir.join("t.passages.wal.jsonl");
        wal::append_batch(
            &log_path,
            1,
            &[PassageOp::Store {
                source: "doc".to_string(),
                text: "導入。\n\n本編。".to_string(),
                questions: Vec::new(),
                sections: Vec::new(),
                locators: vec![(
                    1,
                    Locator {
                        kind: "page".to_string(),
                        value: "12".to_string(),
                    },
                )],
                stored_at: None,
                date: None,
                tags: Vec::new(),
            }],
        )
        .unwrap();
        let store = PassageStore::load(
            dir.join("t.passages.bin"),
            &dir.join("t.sources.json"),
            log_path,
            0,
            true,
        )
        .unwrap()
        .0;
        assert_eq!(
            store.get("doc").unwrap().locators,
            vec![(
                1,
                Locator {
                    kind: "page".to_string(),
                    value: "12".to_string(),
                },
            )]
        );
    }

    /// The submission → WAL → replay → snapshot → reload chain for the
    /// #167 metadata trio, with a caller-supplied `stored_at` (the
    /// import path): every hop must hand it through untouched.
    #[test]
    fn source_metadata_round_trips_through_wal_replay_and_compaction() {
        let dir = scratch_dir("meta-roundtrip");
        let meta = SourceMeta {
            stored_at: Some(1_700_000_000),
            date: Some(1_500_000_000),
            tags: vec!["蔵".to_string(), "酒".to_string()],
        };
        {
            let store = open(&dir);
            let mut passages = BTreeMap::new();
            passages.insert(
                "doc".to_string(),
                PassageSubmission {
                    text: "本文。".to_string(),
                    questions: Vec::new(),
                    sections: Vec::new(),
                    locators: Vec::new(),
                    meta: meta.clone(),
                },
            );
            store.store(passages).unwrap();
        }
        // Crash shape: everything lives in the WAL alone.
        let replayed = open(&dir);
        assert_eq!(replayed.get("doc").unwrap().meta, meta);
        replayed.compact().unwrap();
        drop(replayed);
        // And again from the snapshot alone.
        let reborn = open(&dir);
        assert_eq!(reborn.get("doc").unwrap().meta, meta);
        assert_eq!(reborn.source_entries(), vec![("doc".to_string(), meta)]);
    }

    /// A submission with no `stored_at` is stamped once, at the write;
    /// the stamp replays from the WAL rather than being re-taken.
    #[test]
    fn a_store_without_a_stored_at_stamps_the_write_time_once() {
        let dir = scratch_dir("meta-stamp");
        let before = now_epoch_secs();
        let stamped = {
            let store = open(&dir);
            store.store(batch(&[("doc", "本文。")])).unwrap();
            let stamped = store.get("doc").unwrap().meta.stored_at;
            let after = now_epoch_secs();
            let value = stamped.expect("the store stamps when the submission carries nothing");
            assert!(
                (before..=after).contains(&value),
                "stamped {value} outside [{before}, {after}]"
            );
            stamped
        };
        let reborn = open(&dir);
        assert_eq!(
            reborn.get("doc").unwrap().meta.stored_at,
            stamped,
            "replay reads the logged stamp, never the clock"
        );
    }

    /// Re-storing replaces metadata wholesale, like text and questions:
    /// tags do not merge, and the stamp is re-taken.
    #[test]
    fn re_storing_a_source_wholesale_replaces_its_metadata() {
        let dir = scratch_dir("meta-restore");
        let store = open(&dir);
        let mut passages = BTreeMap::new();
        passages.insert(
            "doc".to_string(),
            PassageSubmission {
                text: "旧版。".to_string(),
                questions: Vec::new(),
                sections: Vec::new(),
                locators: Vec::new(),
                meta: SourceMeta {
                    stored_at: Some(1_000),
                    date: Some(2_000),
                    tags: vec!["旧".to_string()],
                },
            },
        );
        store.store(passages).unwrap();
        store.store(batch(&[("doc", "新版。")])).unwrap();
        let meta = store.get("doc").unwrap().meta.clone();
        assert!(meta.tags.is_empty(), "tags never merge across stores");
        assert_eq!(meta.date, None);
        assert!(
            meta.stored_at.is_some_and(|at| at >= 1_000),
            "the bare re-store is re-stamped, not left on the old stamp"
        );
    }

    #[test]
    fn source_filter_matches_pins_absent_metadata_semantics() {
        let with = |meta: SourceMeta| {
            PassageRecord::new(
                Arc::from("本文。"),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                meta,
            )
            .0
        };
        let bare = with(SourceMeta::default());
        let tagged = with(SourceMeta {
            stored_at: Some(100),
            date: None,
            tags: vec!["酒".to_string(), "蔵".to_string()],
        });
        let dated = with(SourceMeta {
            stored_at: Some(100),
            date: Some(50),
            tags: Vec::new(),
        });
        let filter = |tags: &[&str], since: Option<u64>, until: Option<u64>| SourceFilter {
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            since,
            until,
        };

        // Absent metadata is non-matching under each filter kind.
        assert!(!filter(&["酒"], None, None).matches(&bare));
        assert!(!filter(&[], Some(0), None).matches(&bare));
        assert!(!filter(&[], None, Some(u64::MAX)).matches(&bare));
        // An unconstrained filter matches everything.
        assert!(filter(&[], None, None).matches(&bare));

        // Tags are any-of.
        assert!(filter(&["酒", "無関係"], None, None).matches(&tagged));
        assert!(!filter(&["無関係"], None, None).matches(&tagged));

        // The window is half-open [since, until) over date ?? stored_at.
        assert!(filter(&[], Some(100), None).matches(&tagged));
        assert!(!filter(&[], Some(101), None).matches(&tagged));
        assert!(filter(&[], None, Some(101)).matches(&tagged));
        assert!(
            !filter(&[], None, Some(100)).matches(&tagged),
            "until is exclusive"
        );

        // A user-supplied date beats the stamp.
        assert!(filter(&[], Some(40), Some(60)).matches(&dated));
        assert!(!filter(&[], Some(90), Some(110)).matches(&dated));

        // Tag and time constraints AND together.
        assert!(filter(&["蔵"], Some(100), Some(101)).matches(&tagged));
        assert!(!filter(&["蔵"], Some(101), None).matches(&tagged));
    }

    #[test]
    fn eligible_sources_reports_the_filtered_set_and_the_total() {
        let dir = scratch_dir("meta-eligible");
        let store = open(&dir);
        let mut passages = BTreeMap::new();
        for (source, tags) in [("a", vec!["酒"]), ("b", vec!["蔵"]), ("c", vec![])] {
            passages.insert(
                source.to_string(),
                PassageSubmission {
                    text: "本文。".to_string(),
                    questions: Vec::new(),
                    sections: Vec::new(),
                    locators: Vec::new(),
                    meta: SourceMeta {
                        stored_at: None,
                        date: None,
                        tags: tags.into_iter().map(str::to_string).collect(),
                    },
                },
            );
        }
        store.store(passages).unwrap();
        let (eligible, total) = store.eligible_sources(&SourceFilter {
            tags: vec!["酒".to_string()],
            since: None,
            until: None,
        });
        assert_eq!(total, 3);
        assert_eq!(
            eligible.into_iter().collect::<Vec<_>>(),
            vec!["a".to_string()]
        );
    }

    #[test]
    fn a_legacy_s1_snapshot_loads_with_empty_questions_and_upgrades_on_compaction() {
        let dir = scratch_dir("s1-upgrade");
        // S1 byte-for-byte: magic, watermark, count, [key, text] chunks
        // — the S2 layout minus the question blocks.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"TAGURUS1");
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        for chunk in ["old-doc", "旧本文。"] {
            bytes.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            bytes.extend_from_slice(chunk.as_bytes());
        }
        fs::write(dir.join("t.passages.bin"), &bytes).unwrap();

        let store = open(&dir);
        let record = store.get("old-doc").unwrap();
        assert_eq!(record.text.as_ref(), "旧本文。");
        assert!(record.questions.is_empty());
        store.compact().unwrap();
        drop(store);

        let head = fs::read(dir.join("t.passages.bin")).unwrap();
        assert_eq!(&head[..8], b"TAGURUS6", "the rewrite upgrades the format");
        let reborn = open(&dir);
        assert_eq!(text(&reborn, "old-doc").as_deref(), Some("旧本文。"));
    }

    #[test]
    fn a_legacy_s2_snapshot_loads_with_empty_sections_and_upgrades_on_compaction() {
        let dir = scratch_dir("s2-upgrade");
        // S2 byte-for-byte: magic, watermark, count, [key, text,
        // question block] — the S3 layout minus the section blocks.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"TAGURUS2");
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        for chunk in ["old-doc", "旧本文。"] {
            bytes.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            bytes.extend_from_slice(chunk.as_bytes());
        }
        bytes.extend_from_slice(&1u32.to_le_bytes()); // one question
        bytes.extend_from_slice(&0u32.to_le_bytes()); // at paragraph 0
        let question = "旧本文とは?".as_bytes();
        bytes.extend_from_slice(&(question.len() as u32).to_le_bytes());
        bytes.extend_from_slice(question);
        fs::write(dir.join("t.passages.bin"), &bytes).unwrap();

        let store = open(&dir);
        let record = store.get("old-doc").unwrap();
        assert_eq!(record.text.as_ref(), "旧本文。");
        assert_eq!(record.questions, vec![(0, "旧本文とは?".to_string())]);
        assert!(record.sections.is_empty());
        store.compact().unwrap();
        drop(store);

        let head = fs::read(dir.join("t.passages.bin")).unwrap();
        assert_eq!(&head[..8], b"TAGURUS6", "the rewrite upgrades the format");
        let reborn = open(&dir);
        assert_eq!(text(&reborn, "old-doc").as_deref(), Some("旧本文。"));
    }

    #[test]
    fn passage_snapshot_rejects_truncated_or_garbage_bytes() {
        let sources: BTreeMap<String, Arc<PassageRecord>> = [(
            "a".to_string(),
            PassageRecord::new(
                Arc::from("text"),
                vec![(0, "何のtext?".to_string())],
                Vec::new(),
                Vec::new(),
                SourceMeta::default(),
            )
            .0,
        )]
        .into_iter()
        .collect();
        let bytes = snapshot_to_bytes(&sources, &BTreeMap::new(), 7);
        let (parsed, _, watermark) = snapshot_from_bytes(&bytes).unwrap();
        assert_eq!(watermark, 7);
        assert_eq!(watermark_in_header(&bytes[..16]), Some(7));
        assert_eq!(watermark_in_header(&bytes[..15]), None);
        assert_eq!(watermark_in_header(b"unknown magic and more"), None);
        assert_eq!(parsed["a"].text.as_ref(), "text");
        assert_eq!(parsed["a"].questions, vec![(0, "何のtext?".to_string())]);

        assert!(snapshot_from_bytes(b"garbage").is_none());
        assert!(snapshot_from_bytes(&bytes[..bytes.len() - 1]).is_none());
        let mut padded = bytes.clone();
        padded.push(0);
        assert!(
            snapshot_from_bytes(&padded).is_none(),
            "trailing bytes are corruption, not slack"
        );
    }

    #[test]
    fn snapshot_checksum_rejects_a_flipped_byte_and_s3_s4_s5_load_without_locators_or_meta() {
        let sources: BTreeMap<String, Arc<PassageRecord>> = [(
            "doc".to_string(),
            PassageRecord::new(
                Arc::from("第1段落。"),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                SourceMeta::default(),
            )
            .0,
        )]
        .into_iter()
        .collect();
        let bytes = snapshot_to_bytes(&sources, &BTreeMap::new(), 7);
        assert!(
            bytes.starts_with(S6_SNAPSHOT_MAGIC),
            "no annotations, no new format"
        );
        assert!(snapshot_from_bytes(&bytes).is_some());

        // Flip one watermark byte: structurally the snapshot still
        // parses perfectly — it just carries a different watermark.
        // Only the checksum can refuse it.
        let mut flipped = bytes.clone();
        flipped[9] ^= 0x01;
        assert!(
            snapshot_from_bytes(&flipped).is_none(),
            "a parseable bitflip must fail the checksum"
        );

        // The S5 layout is S6's minus the per-record locator block —
        // for this locator-less single record, its trailing 4 bytes
        // (an empty locator table) before the footer. Stripped and
        // resealed under the S5 magic, it must load with no locators:
        // the pre-#346 file, read forever.
        let mut s5 = bytes[..bytes.len() - 4 - 4].to_vec();
        s5[..8].copy_from_slice(S5_SNAPSHOT_MAGIC);
        let crc = crate::crc32c::crc32c(&s5);
        s5.extend_from_slice(&crc.to_le_bytes());
        let (parsed, _, watermark) = snapshot_from_bytes(&s5).expect("S5 must keep loading");
        assert_eq!(watermark, 7);
        assert_eq!(parsed["doc"].text.as_ref(), "第1段落。");
        assert!(parsed["doc"].locators.is_empty());

        // The S4 layout is S5's minus the per-record metadata block —
        // for this metadata-less single record, its trailing 6 bytes
        // (two absent stamps, an empty tag table) on top of the
        // locator block already stripped above. Stripped and resealed
        // under the S4 magic, it must load with default metadata: the
        // pre-#167 file, read forever.
        let mut s4 = bytes[..bytes.len() - 4 - 4 - 6].to_vec();
        s4[..8].copy_from_slice(S4_SNAPSHOT_MAGIC);
        let crc = crate::crc32c::crc32c(&s4);
        s4.extend_from_slice(&crc.to_le_bytes());
        let (parsed, _, watermark) = snapshot_from_bytes(&s4).expect("S4 must keep loading");
        assert_eq!(watermark, 7);
        assert_eq!(parsed["doc"].text.as_ref(), "第1段落。");
        assert_eq!(parsed["doc"].meta, SourceMeta::default());

        // The same body as an S3 snapshot — no footer, pre-checksum
        // magic — loads exactly as it did before the footer existed:
        // parsed, unverifiable.
        let mut s3 = bytes[..bytes.len() - 4 - 4 - 6].to_vec();
        s3[..8].copy_from_slice(S3_SNAPSHOT_MAGIC);
        let (parsed, _, watermark) = snapshot_from_bytes(&s3).expect("S3 must keep loading");
        assert_eq!(watermark, 7);
        assert_eq!(parsed["doc"].text.as_ref(), "第1段落。");
    }

    #[test]
    fn passage_snapshot_round_trips_populated_sections() {
        let sources: BTreeMap<String, Arc<PassageRecord>> = [(
            "a".to_string(),
            PassageRecord::new(
                Arc::from("導入。\n\n本編。"),
                Vec::new(),
                vec![(1, "本編".to_string())],
                Vec::new(),
                SourceMeta::default(),
            )
            .0,
        )]
        .into_iter()
        .collect();
        let bytes = snapshot_to_bytes(&sources, &BTreeMap::new(), 3);
        let (parsed, _, watermark) = snapshot_from_bytes(&bytes).unwrap();
        assert_eq!(watermark, 3);
        assert_eq!(parsed["a"].sections, vec![(1, "本編".to_string())]);
    }

    #[test]
    fn passage_snapshot_round_trips_populated_locators() {
        let sources: BTreeMap<String, Arc<PassageRecord>> = [(
            "a".to_string(),
            PassageRecord::new(
                Arc::from("導入。\n\n本編。"),
                Vec::new(),
                Vec::new(),
                vec![(
                    1,
                    Locator {
                        kind: "page".to_string(),
                        value: "12".to_string(),
                    },
                )],
                SourceMeta::default(),
            )
            .0,
        )]
        .into_iter()
        .collect();
        let bytes = snapshot_to_bytes(&sources, &BTreeMap::new(), 3);
        let (parsed, _, watermark) = snapshot_from_bytes(&bytes).unwrap();
        assert_eq!(watermark, 3);
        assert_eq!(
            parsed["a"].locators,
            vec![(
                1,
                Locator {
                    kind: "page".to_string(),
                    value: "12".to_string(),
                },
            )]
        );
    }

    #[test]
    fn passage_snapshot_round_trips_populated_metadata() {
        let sources: BTreeMap<String, Arc<PassageRecord>> = [(
            "a".to_string(),
            PassageRecord::new(
                Arc::from("本文。"),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                SourceMeta {
                    stored_at: Some(1_752_000_000),
                    date: Some(1_600_000_000),
                    tags: vec!["酒".to_string(), "歴史".to_string()],
                },
            )
            .0,
        )]
        .into_iter()
        .collect();
        let bytes = snapshot_to_bytes(&sources, &BTreeMap::new(), 5);
        let (parsed, _, watermark) = snapshot_from_bytes(&bytes).unwrap();
        assert_eq!(watermark, 5);
        assert_eq!(
            parsed["a"].meta,
            SourceMeta {
                stored_at: Some(1_752_000_000),
                date: Some(1_600_000_000),
                tags: vec!["歴史".to_string(), "酒".to_string()],
            },
            "tags come back in their sorted, deduplicated form"
        );
    }

    #[test]
    fn load_propagates_a_real_snapshot_read_error_not_just_not_found() {
        // The `NotFound` guard (only `NotFound` means "no snapshot
        // yet, fall back to legacy/empty") — a `with true` mutant
        // would fold ANY read error into that same fallback, silently
        // starting from an empty map instead of refusing the boot.
        // The next compaction would then overwrite the real snapshot
        // with the truncated map: silent data loss.
        let dir = scratch_dir("load-snapshot-not-a-file");
        let snapshot_path = dir.join("t.passages.bin");
        fs::create_dir(&snapshot_path).unwrap();
        let error = PassageStore::load(
            snapshot_path,
            &dir.join("t.sources.json"),
            dir.join("t.passages.wal.jsonl"),
            0,
            true,
        )
        .expect_err("a directory in place of the snapshot is not NotFound");
        assert_ne!(error.kind(), io::ErrorKind::NotFound, "{error}");
    }

    #[test]
    fn compact_truncates_the_log_to_zero_pending_bytes_in_the_normal_case() {
        // `compact_locked`'s `next_seq == seen_seq` guard: existing
        // tests only check the on-disk WAL file length after compact,
        // never the in-memory `pending_log_bytes()` a `with false`-
        // style flip on this guard (never truncating in memory, even
        // though the disk truncation itself may still run) would
        // leave stale.
        let dir = scratch_dir("compact-zeroes-pending-bytes");
        let store = open(&dir);
        store.store(batch(&[("a", "本文")])).unwrap();
        assert!(store.pending_log_bytes() > 0);
        store.compact().unwrap();
        assert_eq!(store.pending_log_bytes(), 0);
    }

    #[test]
    fn disk_bytes_match_the_files_when_a_compaction_lands_but_its_fsync_fails() {
        let dir = scratch_dir("compact-unsynced-disk-bytes");
        let store = open(&dir);
        store.store(batch(&[("a", "本文")])).unwrap();

        crate::storage::fail_publish_syncs_after(0);
        store
            .compact()
            .expect_err("the failed sync fails the compaction");
        assert!(!crate::storage::clear_publish_sync_fault());

        let bytes = store.disk_bytes();
        let len = |path: &Path| fs::metadata(path).unwrap().len();
        assert!(bytes.snapshot > 0);
        assert_eq!(bytes.snapshot, len(&store.snapshot_path));
        assert_eq!(bytes.log, len(&store.log_path));
    }

    #[test]
    fn a_failed_log_reset_recounts_the_bytes_on_disk() {
        let dir = scratch_dir("compact-reset-drift");
        let store = open(&dir);
        store.store(batch(&[("a", "本文")])).unwrap();
        assert!(store.pending_log_bytes() > 0);

        // The shrink landed; the reset then reports failure.
        let log_path = store.log_path.clone();
        pause_next_compact_after_read(move || {
            fs::OpenOptions::new()
                .write(true)
                .open(&log_path)
                .unwrap()
                .set_len(0)
                .unwrap();
            wal::fail_truncates_after(0);
        });
        store.compact().unwrap();

        assert_eq!(fs::metadata(&store.log_path).unwrap().len(), 0);
        assert_eq!(store.disk_bytes().log, 0);

        // The reset fails before shrinking anything: the bytes still count.
        store.store(batch(&[("b", "別の本文")])).unwrap();
        pause_next_compact_after_read(|| wal::fail_truncates_after(0));
        store.compact().unwrap();

        let left = fs::metadata(&store.log_path).unwrap().len();
        assert!(left > 0);
        assert_eq!(store.disk_bytes().log, left);
    }

    #[test]
    fn a_write_retries_a_compaction_that_landed_but_whose_fsync_failed() {
        let dir = scratch_dir("compact-unsynced-retry");
        let store = open(&dir);
        let floor = COMPACT_FLOOR_BYTES as usize;
        store.store(batch(&[("a", &"x".repeat(floor))])).unwrap();
        assert_eq!(store.compaction_totals().0, 1);

        crate::storage::fail_publish_syncs_after(0);
        store
            .store(batch(&[("b", &"y".repeat(floor + floor / 4))]))
            .unwrap();
        assert!(!crate::storage::clear_publish_sync_fault());
        assert!(store.pending_log_bytes() > 0);
        assert!(store.pending_log_bytes() < store.disk_bytes().snapshot);

        store.store(batch(&[("c", "本文")])).unwrap();

        assert_eq!(store.pending_log_bytes(), 0);
        let bytes = store.disk_bytes();
        let len = |path: &Path| fs::metadata(path).unwrap().len();
        assert_eq!(bytes.snapshot, len(&store.snapshot_path));
        assert_eq!(bytes.log, len(&store.log_path));
    }

    #[test]
    fn filter_markers_drops_exactly_at_the_paragraph_count_boundary() {
        // 2 paragraphs (indices 0, 1); a marker naming index 2 (==
        // count) must drop — only strictly-less-than count is valid.
        // Existing marker tests use a far-out-of-range index (9),
        // which a `<`->`<=`/`==` mutant would also (correctly) drop,
        // masking the exact boundary this pins.
        let (record, drops) = PassageRecord::new(
            Arc::from("一つ目。\n\n二つ目。"),
            Vec::new(),
            vec![
                (1, "後編".to_string()),
                (2, "存在しない段落への見出し".to_string()),
            ],
            Vec::new(),
            SourceMeta::default(),
        );
        assert_eq!(record.sections, vec![(1, "後編".to_string())]);
        assert_eq!(drops.sections, 1);
    }

    #[test]
    fn a_corrupt_snapshot_is_a_load_error_not_an_empty_store() {
        let dir = scratch_dir("strict");
        fs::write(dir.join("t.passages.bin"), b"not a snapshot").unwrap();
        let error = PassageStore::load(
            dir.join("t.passages.bin"),
            &dir.join("t.sources.json"),
            dir.join("t.passages.wal.jsonl"),
            0,
            true,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        // This error is the body of a client-facing 500
        // (`passages_unreadable`), so the server's own filesystem
        // layout must not ride along in it — the operator's copy of
        // that detail is the log line beside the error, not this
        // string. Pinned here because the path is one `format!` away
        // from coming back and nothing about the kind would notice.
        assert!(
            !error.to_string().contains("t.passages.bin"),
            "the client-facing error must not carry the snapshot path: {error}"
        );
    }

    fn leave_an_uncompacted_log(dir: &Path) {
        let store = open(dir);
        store
            .store(batch(&[("a", "本文A"), ("b", "本文B")]))
            .unwrap();
        assert!(store.pending_log_bytes() > 0);
    }

    fn note(store: &PassageStore) -> Result<Annotation, AnnotateError> {
        store.annotate("a", None, "note".to_string(), None, "n1".to_string())
    }

    #[test]
    fn a_reload_over_the_log_backstop_takes_the_first_growing_write() {
        type Write = fn(&PassageStore);
        let growing_writes: [(&str, Write); 3] = [
            ("store", |store| {
                store.store(batch(&[("c", "本文C")])).unwrap();
            }),
            ("annotate", |store| {
                note(store).unwrap();
            }),
            ("merge", |store| {
                let restored = Annotation {
                    id: "n1".to_string(),
                    paragraph: None,
                    body: "note".to_string(),
                    text_sha256: "0".repeat(64),
                    created_at: 1,
                    author: None,
                };
                assert_eq!(store.merge_annotations("a", &[restored]).unwrap(), 1);
            }),
        ];
        for (name, write) in growing_writes {
            let dir = scratch_dir(&format!("backstop-reload-{name}"));
            leave_an_uncompacted_log(&dir);

            let store = open_capped(&dir, 1);
            write(&store);
            let sources = store.source_ids();
            let annotations = store.annotations(None).len();
            assert_eq!(sources.len() + annotations, 3, "{name}");
            drop(store);

            let store = open_capped(&dir, 1);
            assert_eq!(store.source_ids(), sources, "{name}");
            assert_eq!(store.annotations(None).len(), annotations, "{name}");
            assert_eq!(text(&store, "a").as_deref(), Some("本文A"), "{name}");
        }
    }

    fn refuse_a_write_while_compaction_fails(store: &PassageStore) {
        crate::storage::fail_persistence_ops_after(0);
        let error = store.store(batch(&[("c", "本文C")])).unwrap_err();
        assert!(!crate::storage::clear_persistence_fault());
        assert!(error.to_string().contains("cap 1"), "{error}");
        assert_eq!(text(store, "c"), None);
    }

    fn age_the_failed_compaction(store: &PassageStore) {
        let mut inner = store.inner.write();
        let failed_at = inner.compaction_failed_at.unwrap();
        inner.compaction_failed_at = failed_at.checked_sub(COMPACTION_RETRY);
        assert!(inner.compaction_failed_at.is_some());
    }

    #[test]
    fn a_pending_log_that_could_not_be_compacted_is_tried_again_only_after_a_while() {
        let dir = scratch_dir("pending-log-retry");
        leave_an_uncompacted_log(&dir);
        let store = open(&dir);
        let pending = store.pending_log_bytes();

        crate::storage::fail_persistence_ops_after(0);
        store.compact_pending_log();
        assert!(!crate::storage::clear_persistence_fault());
        assert_eq!(store.pending_log_bytes(), pending);

        store.compact_pending_log();
        assert_eq!(store.pending_log_bytes(), pending);

        age_the_failed_compaction(&store);
        store.compact_pending_log();
        assert_eq!(store.pending_log_bytes(), 0);
        let compactions = store.compaction_totals();
        store.compact_pending_log();
        assert_eq!(store.compaction_totals(), compactions);
        assert_eq!(text(&store, "b").as_deref(), Some("本文B"));
    }

    #[test]
    fn a_large_snapshot_is_rewritten_for_its_pending_log_only_once_in_a_while() {
        let dir = scratch_dir("pending-log-large-snapshot");
        let store = open(&dir);
        let large = "あ".repeat(COMPACT_FLOOR_BYTES as usize / 3 + 1);
        store.store(batch(&[("large", &large)])).unwrap();
        store.compact().unwrap();

        store.store(batch(&[("a", "本文A")])).unwrap();
        store.compact_pending_log();
        assert_eq!(store.pending_log_bytes(), 0);

        store.store(batch(&[("b", "本文B")])).unwrap();
        store.compact_pending_log();
        assert!(store.pending_log_bytes() > 0);

        {
            let mut inner = store.inner.write();
            let compacted_at = inner.pending_log_compacted_at.unwrap();
            inner.pending_log_compacted_at = compacted_at.checked_sub(COMPACTION_RETRY);
            assert!(inner.pending_log_compacted_at.is_some());
        }
        store.compact_pending_log();
        assert_eq!(store.pending_log_bytes(), 0);
    }

    #[test]
    fn a_snapshot_of_exactly_the_floor_is_rewritten_for_every_pending_log() {
        let dir = scratch_dir("pending-log-floor-snapshot");
        let store = open(&dir);
        store.store(batch(&[("a", "本文A")])).unwrap();
        store.compact_pending_log();
        assert_eq!(store.pending_log_bytes(), 0);

        store.inner.write().snapshot_bytes = COMPACT_FLOOR_BYTES;
        store.store(batch(&[("b", "本文B")])).unwrap();
        store.compact_pending_log();
        assert_eq!(store.pending_log_bytes(), 0);
    }

    #[test]
    fn the_log_backstop_refuses_growth_but_not_retracts_while_compaction_fails() {
        let dir = scratch_dir("backstop");
        leave_an_uncompacted_log(&dir);
        let store = open_capped(&dir, 1);

        refuse_a_write_while_compaction_fails(&store);
        assert!(matches!(note(&store), Err(AnnotateError::Io(_))));
        assert!(store.annotations(None).is_empty());
        assert!(
            store.retract("b").unwrap().passage,
            "retracts must stay allowed"
        );
        assert_eq!(text(&store, "a").as_deref(), Some("本文A"));
    }

    #[test]
    fn a_failed_compaction_at_the_log_backstop_is_retried_after_an_interval() {
        let dir = scratch_dir("backstop-retry");
        leave_an_uncompacted_log(&dir);
        let store = open_capped(&dir, 1);
        refuse_a_write_while_compaction_fails(&store);

        store.store(batch(&[("c", "本文C")])).unwrap_err();
        assert_eq!(store.compaction_totals().0, 0);

        age_the_failed_compaction(&store);
        refuse_a_write_while_compaction_fails(&store);

        age_the_failed_compaction(&store);
        store.store(batch(&[("c", "本文C")])).unwrap();
        assert_eq!(text(&store, "c").as_deref(), Some("本文C"));
    }

    #[test]
    fn a_compaction_that_lands_ends_the_wait_of_an_earlier_failure() {
        let dir = scratch_dir("backstop-wait-ends");
        leave_an_uncompacted_log(&dir);
        let store = open_capped(&dir, 1);
        refuse_a_write_while_compaction_fails(&store);

        store.compact().unwrap();
        let grown = "本文".repeat(200);
        store.store(batch(&[("c", &grown)])).unwrap();
        assert!(store.is_past_backstop());
        store.store(batch(&[("d", "本文D")])).unwrap();
        assert_eq!(text(&store, "d").as_deref(), Some("本文D"));
    }

    #[test]
    fn a_write_at_the_log_cap_compacts_first_and_one_below_it_does_not() {
        for (cap_over_the_log, compactions) in [(0, 1), (1, 0)] {
            let dir = scratch_dir(&format!("backstop-edge-{cap_over_the_log}"));
            leave_an_uncompacted_log(&dir);
            let log_bytes = open(&dir).pending_log_bytes() as usize;

            let store = open_capped(&dir, log_bytes + cap_over_the_log);
            store.store(batch(&[("c", "本文C")])).unwrap();
            assert_eq!(store.compaction_totals().0, compactions);
        }
    }

    #[test]
    fn store_refuses_growth_only_past_both_the_cap_and_twice_the_snapshot() {
        // The backstop's SECOND condition is `log_bytes >= 2 *
        // snapshot_bytes`, not `2 + snapshot_bytes` or any other
        // arithmetic — set the accounting directly (real byte counts
        // are fiddly to hand-compute exactly) to a point past the cap
        // and past `2 + snapshot_bytes` but still under `2 *
        // snapshot_bytes`, where only the correct formula must NOT
        // refuse.
        let dir = scratch_dir("store-backstop-factor");
        let store = open_capped(&dir, 100);
        {
            let mut inner = store.inner.write();
            inner.snapshot_bytes = 200;
            inner.log_bytes = 250;
        }
        store
            .store(batch(&[("a", "x")]))
            .expect("log_bytes (250) is under 2x snapshot_bytes (400); must not be refused");
        assert_eq!(store.compaction_totals().0, 0);
    }

    #[test]
    fn append_and_apply_locked_triggers_compaction_only_past_the_ratio_not_a_flat_addition() {
        // `COMPACT_RATIO * inner.snapshot_bytes` with COMPACT_RATIO ==
        // 1 disagrees with a `+` mutant by exactly one byte — measure
        // the real WAL bytes one store() of this shape appends (a
        // fresh store, seq 1) from an independent probe store, then
        // land log_bytes at exactly `snapshot_bytes + 1` on a second,
        // matching first-ever store() so only the multiplication
        // formula triggers compaction there.
        let probe_dir = scratch_dir("append-compact-trigger-factor-probe");
        let probe = open(&probe_dir);
        probe.store(pinned_batch(&[("a", "x")])).unwrap();
        let appended = probe.pending_log_bytes();
        assert!(appended > 0);

        let dir = scratch_dir("append-compact-trigger-factor");
        let store = open(&dir);
        let snapshot_bytes = 5_000_000u64; // past COMPACT_FLOOR_BYTES (4 MiB)
        {
            let mut inner = store.inner.write();
            inner.snapshot_bytes = snapshot_bytes;
            inner.log_bytes = snapshot_bytes + 1 - appended;
        }
        store.store(pinned_batch(&[("a", "x")])).unwrap();
        assert_eq!(
            store.compaction_totals().0,
            1,
            "log_bytes landing at snapshot_bytes + 1 must trigger past the ratio threshold"
        );
    }

    #[test]
    fn append_and_apply_locked_does_not_compact_when_log_bytes_exactly_equals_the_threshold() {
        // The OUTER comparison itself is strict `>`, not `>=` — same
        // technique as the sibling test above, but landing log_bytes
        // at EXACTLY the threshold (not one past it), where only `>`
        // must NOT trigger.
        let probe_dir = scratch_dir("append-compact-trigger-strict-probe");
        let probe = open(&probe_dir);
        probe.store(pinned_batch(&[("a", "x")])).unwrap();
        let appended = probe.pending_log_bytes();
        assert!(appended > 0);

        let dir = scratch_dir("append-compact-trigger-strict");
        let store = open(&dir);
        let snapshot_bytes = 5_000_000u64; // past COMPACT_FLOOR_BYTES (4 MiB)
        {
            let mut inner = store.inner.write();
            inner.snapshot_bytes = snapshot_bytes;
            inner.log_bytes = snapshot_bytes - appended;
        }
        store.store(pinned_batch(&[("a", "x")])).unwrap();
        assert_eq!(
            store.compaction_totals().0,
            0,
            "log_bytes landing exactly at the threshold must not trigger a compaction"
        );
    }

    /// The mechanism behind the #867 flake, pinned so the threshold
    /// tests above stay honest: the WAL record ends in a decimal CRC
    /// of variable width over content that includes `stored_at`, so an
    /// unpinned submission's appended size can change from one second
    /// to the next, while a pinned one appends the same bytes in every
    /// store — the probe-then-land technique is sound only with the
    /// stamp pinned.
    #[test]
    fn a_pinned_stored_at_appends_the_same_wal_bytes_in_every_store() {
        let first = open(&scratch_dir("pinned-append-first"));
        first.store(pinned_batch(&[("a", "x")])).unwrap();
        let second = open(&scratch_dir("pinned-append-second"));
        second.store(pinned_batch(&[("a", "x")])).unwrap();
        assert_eq!(first.pending_log_bytes(), second.pending_log_bytes());
        // And the size really does depend on the stamp: a different
        // `stored_at` whose record CRC has a different decimal width
        // appends a different count — searched for, since which stamps
        // produce which widths is the checksum's business, not ours.
        let base = first.pending_log_bytes();
        let differing = (1_700_000_001u64..1_700_000_400).find(|&stamp| {
            let store = open(&scratch_dir("pinned-append-search"));
            let mut submissions = batch(&[("a", "x")]);
            for submission in submissions.values_mut() {
                submission.meta.stored_at = Some(stamp);
            }
            store.store(submissions).unwrap();
            store.pending_log_bytes() != base
        });
        assert!(
            differing.is_some(),
            "some stamp within 400 seconds must yield a CRC of another decimal width"
        );
    }

    #[test]
    fn compact_if_log_outgrew_snapshot_multiplies_by_the_ratio_not_adds_it() {
        // Same `COMPACT_RATIO * inner.snapshot_bytes` formula as
        // `append_and_apply_locked`'s trigger, but reached through the
        // caller-supplied-floor entrance instead — a pure read (no
        // append happens here), so the accounting can be set directly
        // with no probe needed. `floor_bytes: 0` removes the `.max`
        // floor from the picture entirely.
        let dir = scratch_dir("compact-if-outgrew-factor");
        let store = open(&dir);
        {
            let mut inner = store.inner.write();
            inner.snapshot_bytes = 5_000_000;
            inner.log_bytes = 5_000_001; // > 1*5_000_000, == 1+5_000_000
        }
        assert!(
            store.compact_if_log_outgrew_snapshot(0).unwrap(),
            "log_bytes (snapshot_bytes + 1) must exceed the RATIO*snapshot_bytes threshold"
        );
    }

    #[test]
    fn the_watermark_is_not_waited_for_while_the_store_is_busy() {
        let dir = scratch_dir("watermark-busy");
        let store = open(&dir);
        store.store(batch(&[("a", "本文")])).unwrap();
        assert_eq!(store.watermark_unless_busy(Instant::now()), Some(1));
        let compacting = store.inner.write();
        assert_eq!(store.watermark_unless_busy(Instant::now()), None);
        drop(compacting);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn compact_locked_accumulates_snapshot_bytes_written_not_a_no_op_multiply() {
        // `inner.snapshot_bytes_written += bytes.len() as u64` starts
        // at 0 — a `+=`->`*=` mutant would leave it stuck at 0
        // forever, indistinguishable from a store that never compacted
        // unless a test actually reads the accessor after a real
        // compaction.
        let dir = scratch_dir("compact-snapshot-bytes-written");
        let store = open(&dir);
        store.store(batch(&[("a", "本文")])).unwrap();
        store.compact().unwrap();
        let (_, written) = store.compaction_totals();
        assert!(
            written > 0,
            "the first compaction must add its snapshot size, not multiply by it"
        );
    }

    #[test]
    fn paragraph_returns_the_span_and_text_by_index_and_none_past_the_end() {
        let record = PassageRecord::for_tests("最初の段落。\n\n次の段落。");
        let (span, text) = record.paragraph(0).unwrap();
        assert_eq!(span.index, 0);
        assert_eq!(text, "最初の段落。");
        let (span, text) = record.paragraph(1).unwrap();
        assert_eq!(span.index, 1);
        assert_eq!(text, "次の段落。");
        assert!(
            record.paragraph(2).is_none(),
            "past the end is None, not a panic"
        );
    }

    #[test]
    fn section_for_resolves_the_governing_start_marker_or_none() {
        let record = PassageRecord::new(
            Arc::from("序。\n\n本編一。\n\n本編二。\n\n結び。"),
            Vec::new(),
            vec![(1, "本編".to_string()), (3, "結び".to_string())],
            Vec::new(),
            SourceMeta::default(),
        )
        .0;
        assert_eq!(record.section_for(0), None, "before the first marker");
        assert_eq!(record.section_for(1), Some("本編"), "right on a marker");
        assert_eq!(
            record.section_for(2),
            Some("本編"),
            "extends until the next marker"
        );
        assert_eq!(record.section_for(3), Some("結び"));
        assert_eq!(
            record.section_for(4),
            None,
            "past the end is None, not a panic"
        );
    }

    #[test]
    fn record_bytes_pins_the_byte_estimate_formula() {
        // Every component below has a distinct, coprime-ish size so a
        // `+`<->`*`, `+`<->`-`, or `*`<->`/` mutation anywhere in
        // `record_bytes` changes the total — a hand-derived literal,
        // not a re-derivation of the same formula, is the expected
        // value, so the assertion cannot mask the mutation it targets.
        let source = "abcde"; // 5 bytes
        let text = "para one text\n\npara two text\n\npara three text"; // 45 bytes, 3 paragraphs
        assert_eq!(text.len(), 45);
        let record = PassageRecord::new(
            Arc::from(text),
            vec![(0, "a".to_string()), (1, "bb".to_string())], // 1+8, 2+8
            vec![(0, "S1".to_string()), (2, "Sec3".to_string())], // 2+8, 4+8
            vec![(
                1,
                Locator {
                    kind: "page".to_string(),
                    value: "12".to_string(),
                },
            )], // 4+2+8
            SourceMeta {
                stored_at: Some(1),
                date: Some(2),
                tags: vec!["b".to_string(), "a".to_string()], // sorted+deduped: 1+8, 1+8
            },
        )
        .0;
        assert_eq!(record.paragraphs.len(), 3);
        // Hand-derived literal, not a re-derivation of the formula:
        // 5 (source) + 45 (text) + 3*24 (ParagraphSpan, index+start+end:
        // u32 + hash: u64, padded to 24) + 9 + 10 + 10 + 12 + 14 + 9 + 9
        // (per-entry lengths + 8 overhead each) + 16 (the two epoch
        // stamps) + 64 (SOURCE_OVERHEAD) = 275. Referencing
        // `std::mem::size_of::<ParagraphSpan>()` or `SOURCE_OVERHEAD`
        // here instead would couple this side of the assertion to the
        // same symbols `record_bytes` uses, hiding a mutation to either.
        assert_eq!(record_bytes(source, &record), 275);
    }

    #[test]
    fn compact_floor_bytes_is_four_mebibytes() {
        assert_eq!(COMPACT_FLOOR_BYTES, 4_194_304);
    }

    #[test]
    fn take_refuses_a_length_that_would_overflow_pos_instead_of_wrapping() {
        // `len` here stands in for a wire-supplied u32 chunk length —
        // the exact value `read_chunk` would hand `take` for a
        // corrupted or hostile snapshot. `pos + len` wrapping around
        // usize::MAX would otherwise land back inside the slice and
        // parse garbage as if it were a valid chunk.
        let bytes = [0u8; 4];
        let mut pos = usize::MAX - 1;
        assert_eq!(take(&bytes, &mut pos, 4), None);
        assert_eq!(pos, usize::MAX - 1, "a refused take must not move pos");
    }

    #[test]
    fn read_chunk_refuses_a_wire_length_past_the_remaining_bytes() {
        // A truncated chunk: the declared length (u32::MAX) vastly
        // exceeds what follows the length prefix.
        let mut bytes = u32::MAX.to_le_bytes().to_vec();
        bytes.extend_from_slice(b"short");
        let mut pos = 0usize;
        assert_eq!(read_chunk(&bytes, &mut pos), None);
    }

    mod proptests {
        use super::*;
        use proptest::prelude::*;

        fn proptest_config() -> ProptestConfig {
            let cases = std::env::var("PROPTEST_CASES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(32);
            ProptestConfig {
                cases,
                ..ProptestConfig::default()
            }
        }

        fn word_strategy() -> impl Strategy<Value = &'static str> {
            prop_oneof![
                Just("蔵元"),
                Just("山田錦"),
                Just("精米歩合"),
                Just("杜氏"),
                Just("南部"),
                Just("state"),
                Just("impl"),
                Just("boot"),
                Just("query"),
                Just("index"),
            ]
        }

        fn text_strategy() -> impl Strategy<Value = String> {
            prop::collection::vec(
                prop::collection::vec(word_strategy(), 1..8).prop_map(|words| words.join("")),
                1..5,
            )
            .prop_map(|paragraphs| paragraphs.join("\n\n"))
        }

        fn source_name_strategy() -> impl Strategy<Value = String> {
            "[a-z]{1,8}\\.md"
        }

        /// (paragraph, text) markers for `questions`/`sections`. The
        /// paragraph half is deliberately wider than any generated
        /// text's actual paragraph count, so `PassageRecord::new`
        /// exercises both the keep and the silent-drop path for
        /// out-of-range markers — the same filtering the live store
        /// and WAL replay both depend on.
        fn marker_strategy() -> impl Strategy<Value = (u32, String)> {
            (0u32..10, word_strategy().prop_map(str::to_string))
        }

        fn meta_strategy() -> impl Strategy<Value = SourceMeta> {
            (
                prop::option::of(0u64..2_000_000_000),
                prop::option::of(0u64..2_000_000_000),
                prop::collection::vec(word_strategy().prop_map(str::to_string), 0..4),
            )
                .prop_map(|(stored_at, date, tags)| SourceMeta {
                    stored_at,
                    date,
                    tags,
                })
        }

        /// (paragraph, locator) markers — same shape and same
        /// out-of-range-exercising width as [`marker_strategy`], but
        /// with a typed [`Locator`] payload instead of a bare string.
        fn locator_marker_strategy() -> impl Strategy<Value = (u32, Locator)> {
            (0u32..10, word_strategy()).prop_map(|(paragraph, value)| {
                (
                    paragraph,
                    Locator {
                        kind: "page".to_string(),
                        value: value.to_string(),
                    },
                )
            })
        }

        fn record_strategy() -> impl Strategy<Value = Arc<PassageRecord>> {
            (
                text_strategy(),
                prop::collection::vec(marker_strategy(), 0..4),
                prop::collection::vec(marker_strategy(), 0..4),
                prop::collection::vec(locator_marker_strategy(), 0..4),
                meta_strategy(),
            )
                .prop_map(|(text, questions, sections, locators, meta)| {
                    PassageRecord::new(Arc::from(text), questions, sections, locators, meta).0
                })
        }

        fn corpus_strategy() -> impl Strategy<Value = BTreeMap<String, Arc<PassageRecord>>> {
            prop::collection::vec((source_name_strategy(), record_strategy()), 0..6)
                .prop_map(|entries| entries.into_iter().collect())
        }

        /// Recomputes the CRC-32C footer after a mutation tampers with
        /// an S4 snapshot's body — same discipline as `Context`'s
        /// `resealed` test helper (`context.rs`), and for the same
        /// reason: without resealing, every mutation stops at the
        /// checksum and the structural parser underneath goes
        /// unexercised.
        fn resealed(mut bytes: Vec<u8>) -> Vec<u8> {
            let body = bytes.len() - 4;
            let crc = crate::crc32c::crc32c(&bytes[..body]);
            bytes[body..].copy_from_slice(&crc.to_le_bytes());
            bytes
        }

        proptest! {
            #![proptest_config(proptest_config())]

            #[test]
            fn snapshot_round_trips_through_bytes(
                sources in corpus_strategy(),
                watermark in any::<u64>(),
            ) {
                let bytes = snapshot_to_bytes(&sources, &BTreeMap::new(), watermark);
                let (restored, _, restored_watermark) = snapshot_from_bytes(&bytes)
                    .expect("a freshly serialized snapshot must always decode");
                prop_assert_eq!(restored_watermark, watermark);
                prop_assert_eq!(restored.len(), sources.len());
                for (source, original) in &sources {
                    let record = restored.get(source).expect("every source must survive");
                    prop_assert_eq!(record.text.as_ref(), original.text.as_ref());
                    prop_assert_eq!(&record.paragraphs, &original.paragraphs);
                    prop_assert_eq!(&record.questions, &original.questions);
                    prop_assert_eq!(&record.sections, &original.sections);
                    prop_assert_eq!(&record.locators, &original.locators);
                    prop_assert_eq!(&record.meta, &original.meta);
                }
            }

            #[test]
            fn snapshot_from_bytes_never_panics_on_arbitrary_bytes(
                bytes in prop::collection::vec(any::<u8>(), 0..512),
            ) {
                let _ = snapshot_from_bytes(&bytes);
            }

            #[test]
            fn snapshot_from_bytes_never_panics_on_mutated_s4_bytes(
                sources in corpus_strategy(),
                watermark in any::<u64>(),
                mutations in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..24),
            ) {
                let mut bytes = snapshot_to_bytes(&sources, &BTreeMap::new(), watermark);
                for (pick, value) in mutations {
                    *pick.get_mut(&mut bytes) = value;
                }
                let mutated = resealed(bytes);
                let _ = snapshot_from_bytes(&mutated);
            }

            #[test]
            fn snapshot_from_bytes_never_panics_on_mutated_s3_bytes(
                sources in corpus_strategy(),
                watermark in any::<u64>(),
                mutations in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..24),
            ) {
                let sealed = snapshot_to_bytes(&sources, &BTreeMap::new(), watermark);
                let mut bytes = sealed[..sealed.len() - 4].to_vec();
                bytes[..8].copy_from_slice(S3_SNAPSHOT_MAGIC);
                for (pick, value) in mutations {
                    *pick.get_mut(&mut bytes) = value;
                }
                let _ = snapshot_from_bytes(&bytes);
            }
        }
    }

    fn annotate(
        store: &PassageStore,
        source: &str,
        paragraph: Option<u32>,
        id: &str,
    ) -> Annotation {
        store
            .annotate(
                source,
                paragraph,
                format!("note {id}"),
                Some("ci".into()),
                id.into(),
            )
            .unwrap()
    }

    fn notes(store: &PassageStore, source: &str) -> Vec<(String, bool)> {
        store
            .annotations(Some(source))
            .into_iter()
            .map(|view| (view.annotation.id, view.stale))
            .collect()
    }

    #[test]
    fn annotations_survive_replay_and_compaction_byte_for_byte() {
        let dir = scratch_dir("annotations-durable");
        let store = open(&dir);
        store
            .store(batch(&[("doc", "第1段落。\n\n第2段落。")]))
            .unwrap();
        let on_paragraph = annotate(&store, "doc", Some(1), "a1");
        let on_source = store
            .annotate("doc", None, "whole".into(), None, "a2".into())
            .unwrap();
        assert_eq!(
            on_paragraph.text_sha256,
            crate::sha256::sha256_hex("第2段落。".as_bytes())
        );
        assert_eq!(
            on_source.text_sha256,
            crate::sha256::sha256_hex("第1段落。\n\n第2段落。".as_bytes())
        );
        let written = store.annotations(None);
        drop(store);

        let replayed = open(&dir);
        assert_eq!(replayed.annotations(None), written);
        replayed.compact().unwrap();
        drop(replayed);

        let from_snapshot = open(&dir);
        assert_eq!(from_snapshot.annotations(None), written);
        assert_eq!(
            fs::metadata(dir.join("t.passages.wal.jsonl")).map_or(0, |meta| meta.len()),
            0,
            "the snapshot alone carries them"
        );
    }

    #[test]
    fn a_changed_text_reads_back_stale_and_an_unchanged_one_does_not() {
        let dir = scratch_dir("annotations-stale");
        let store = open(&dir);
        store.store(batch(&[("doc", "一。\n\n二。")])).unwrap();
        annotate(&store, "doc", Some(0), "p0");
        annotate(&store, "doc", Some(1), "p1");
        annotate(&store, "doc", None, "whole");

        store.store(batch(&[("doc", "一。\n\n二。")])).unwrap();
        assert_eq!(
            notes(&store, "doc"),
            [
                ("p0".into(), false),
                ("p1".into(), false),
                ("whole".into(), false)
            ]
        );

        store.store(batch(&[("doc", "一。\n\n弐。")])).unwrap();
        assert_eq!(
            notes(&store, "doc"),
            [
                ("p0".into(), false),
                ("p1".into(), true),
                ("whole".into(), true)
            ]
        );

        store.store(batch(&[("doc", "一。")])).unwrap();
        assert_eq!(
            notes(&store, "doc")[1],
            ("p1".into(), true),
            "a paragraph that no longer exists is stale"
        );
    }

    #[test]
    fn retract_drops_the_passage_with_its_annotations() {
        let dir = scratch_dir("annotations-retract");
        let store = open(&dir);
        store
            .store(batch(&[("doc", "本文。"), ("other", "本文。")]))
            .unwrap();
        annotate(&store, "doc", None, "d1");
        annotate(&store, "doc", None, "d2");
        annotate(&store, "other", None, "o1");

        assert_eq!(
            store.retract("doc").unwrap(),
            Retracted {
                passage: true,
                annotations: 2
            }
        );
        assert!(store.get("doc").is_none());
        assert!(notes(&store, "doc").is_empty());
        assert_eq!(
            store.retract("doc").unwrap(),
            Retracted::default(),
            "nothing left to remove appends nothing"
        );
        drop(store);
        assert_eq!(notes(&open(&dir), "other"), [("o1".into(), false)]);
        assert!(notes(&open(&dir), "doc").is_empty());
    }

    #[test]
    fn replay_keeps_the_annotations_a_logged_keep_annotations_retract_left() {
        let dir = scratch_dir("annotations-replay-keep");
        let store = open(&dir);
        store.store(batch(&[("doc", "本文。")])).unwrap();
        annotate(&store, "doc", None, "k1");
        let next_seq = store.inner.read().next_seq;
        wal::append_batch(
            &store.log_path,
            next_seq,
            &[PassageOp::Retract {
                source: "doc".into(),
                keep_annotations: true,
            }],
        )
        .unwrap();
        drop(store);

        let store = open(&dir);
        assert!(store.get("doc").is_none());
        assert_eq!(notes(&store, "doc"), [("k1".into(), true)]);
        assert_eq!(
            store.retract("doc").unwrap(),
            Retracted {
                passage: false,
                annotations: 1
            },
            "annotations outliving their passage still come off"
        );
        drop(store);
        assert!(notes(&open(&dir), "doc").is_empty());
    }

    #[test]
    fn annotate_refuses_an_unknown_source_and_an_out_of_range_paragraph() {
        let dir = scratch_dir("annotations-refuse");
        let store = open(&dir);
        store.store(batch(&[("doc", "一。\n\n二。")])).unwrap();
        assert!(matches!(
            store.annotate("missing", None, "x".into(), None, "a".into()),
            Err(AnnotateError::UnknownSource)
        ));
        assert!(matches!(
            store.annotate("doc", Some(2), "x".into(), None, "a".into()),
            Err(AnnotateError::ParagraphOutOfRange { paragraphs: 2 })
        ));
        assert!(store.annotations(None).is_empty());
        assert_eq!(store.watermark(), 1, "a refusal appends nothing");
    }

    #[test]
    fn unannotate_removes_by_id_durably_and_reports_absence() {
        let dir = scratch_dir("annotations-unannotate");
        let store = open(&dir);
        store.store(batch(&[("doc", "本文。")])).unwrap();
        annotate(&store, "doc", None, "a1");
        annotate(&store, "doc", None, "a2");
        let watermark = store.watermark();

        assert_eq!(store.unannotate("a1").unwrap().as_deref(), Some("doc"));
        assert_eq!(store.unannotate("a1").unwrap(), None);
        assert_eq!(store.watermark(), watermark + 1);
        drop(store);
        assert_eq!(notes(&open(&dir), "doc"), [("a2".into(), false)]);
    }

    #[test]
    fn merge_annotations_adds_only_ids_no_source_holds_and_never_rewrites() {
        let dir = scratch_dir("annotations-merge");
        let store = open(&dir);
        store
            .store(batch(&[("doc", "本文。"), ("other", "別。")]))
            .unwrap();
        let standing = annotate(&store, "doc", None, "a1");
        let on_other = annotate(&store, "other", None, "a2");
        let mut edited = standing.clone();
        edited.body = "replaced".into();
        let mut fresh = standing.clone();
        fresh.id = "a3".into();
        let mut moved = on_other.clone();
        moved.body = "moved".into();

        assert_eq!(
            store
                .merge_annotations("doc", &[edited, moved, fresh.clone()])
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .annotations(Some("doc"))
                .into_iter()
                .map(|view| view.annotation)
                .collect::<Vec<_>>(),
            [standing, fresh.clone()]
        );
        assert_eq!(notes(&store, "other"), [("a2".into(), false)]);

        let watermark = store.watermark();
        assert_eq!(store.merge_annotations("doc", &[fresh]).unwrap(), 0);
        assert_eq!(store.merge_annotations("doc", &[]).unwrap(), 0);
        assert_eq!(store.watermark(), watermark, "nothing new appends nothing");
        drop(store);
        assert_eq!(
            notes(&open(&dir), "doc"),
            [("a1".into(), false), ("a3".into(), false)]
        );
    }

    #[test]
    fn merge_annotations_writes_nothing_once_the_source_is_gone() {
        let dir = scratch_dir("annotations-merge-orphan");
        let store = open(&dir);
        store.store(batch(&[("doc", "本文。")])).unwrap();
        let annotation = annotate(&store, "doc", None, "a1");
        store.retract("doc").unwrap();
        let watermark = store.watermark();

        assert_eq!(store.merge_annotations("doc", &[annotation]).unwrap(), 0);
        assert_eq!(store.watermark(), watermark);
        assert!(store.annotations(Some("doc")).is_empty());
    }

    #[test]
    fn unheld_annotation_ids_counts_ids_on_no_source() {
        let dir = scratch_dir("annotations-unheld");
        let store = open(&dir);
        store
            .store(batch(&[("doc", "本文。"), ("other", "別。")]))
            .unwrap();
        annotate(&store, "doc", None, "a1");
        annotate(&store, "other", None, "a2");
        assert_eq!(
            store.unheld_annotation_ids(["a1", "a2", "a3", "a4"].into_iter(), None),
            2
        );
        assert_eq!(store.unheld_annotation_ids(std::iter::empty(), None), 0);
        let emptied = BTreeSet::from(["other".to_string()]);
        assert_eq!(
            store.unheld_annotation_ids(["a1", "a2"].into_iter(), Some(&emptied)),
            1,
            "an emptied source's annotations count as gone"
        );
    }

    #[test]
    fn snapshot_with_annotations_reads_every_source_in_write_order() {
        let dir = scratch_dir("annotations-snapshot");
        let store = open(&dir);
        store
            .store(batch(&[("doc", "本文。"), ("other", "別。")]))
            .unwrap();
        let first = annotate(&store, "doc", None, "b");
        let second = annotate(&store, "doc", None, "a");
        let elsewhere = annotate(&store, "other", None, "c");

        let (passages, annotations) = store.snapshot_with_annotations();
        assert_eq!(
            passages
                .iter()
                .map(|(source, _)| source.as_str())
                .collect::<Vec<_>>(),
            ["doc", "other"]
        );
        assert_eq!(
            annotations,
            BTreeMap::from([
                ("doc".to_string(), vec![first, second]),
                ("other".to_string(), vec![elsewhere]),
            ])
        );
    }

    #[test]
    fn a_corrupt_log_is_reported_without_its_path_or_contents() {
        let dir = scratch_dir("passages-wal-path");
        let log_path = dir.join("t.passages.wal.jsonl");
        fs::write(&log_path, "{\"seq\":\"leaked-value\"}\n").unwrap();
        wal::append_batch(
            &log_path,
            1,
            &[PassageOp::Retract {
                source: "doc".to_string(),
                keep_annotations: false,
            }],
        )
        .unwrap();

        let Err(error) = PassageStore::load(
            dir.join("t.passages.bin"),
            &dir.join("t.sources.json"),
            log_path,
            0,
            true,
        ) else {
            panic!("a record that does not parse refuses the load");
        };
        let message = error.to_string();
        assert_eq!(
            message,
            "the passage log is unreadable — the server log names the record; restore the \
             context from backup"
        );
    }

    #[test]
    fn the_footprint_counts_annotations_and_releases_them() {
        let dir = scratch_dir("annotations-footprint");
        let store = open(&dir);
        store.store(batch(&[("doc", "本文。")])).unwrap();
        let baseline = store.footprint();

        let annotation = annotate(&store, "doc", None, "a1");
        let one = annotation_bytes("doc", &annotation);
        assert_eq!(store.footprint(), baseline + one);

        let mut longer = annotation.clone();
        longer.body.push_str("ずっと長い本文");
        let writer = store.writer.lock();
        store
            .append_and_apply_locked(
                &writer,
                &[PassageOp::Annotate {
                    source: "doc".into(),
                    annotation: longer.clone(),
                }],
            )
            .unwrap();
        drop(writer);
        assert_eq!(
            store.footprint(),
            baseline + annotation_bytes("doc", &longer),
            "a replacement swaps its bytes, never adds them"
        );
        drop(store);
        assert_eq!(
            open(&dir).footprint(),
            baseline + annotation_bytes("doc", &longer),
            "the reload counts them the same way"
        );

        let store = open(&dir);
        store.unannotate("a1").unwrap();
        assert_eq!(store.footprint(), baseline);
        annotate(&store, "doc", None, "a2");
        store.retract("doc").unwrap();
        assert_eq!(store.footprint(), 0);
    }

    #[test]
    fn annotation_bytes_counts_every_field() {
        let annotation = Annotation {
            id: "id".into(),
            paragraph: Some(3),
            body: "body!".into(),
            text_sha256: "hash".into(),
            created_at: 1,
            author: Some("key".into()),
        };
        assert_eq!(
            annotation_bytes("src", &annotation),
            3 + 2 + 5 + 4 + 3 + SOURCE_OVERHEAD
        );
    }

    #[test]
    fn annotation_snapshot_round_trips_every_field_and_rejects_a_bad_author_flag() {
        let sources: BTreeMap<String, Arc<PassageRecord>> =
            [("doc".to_string(), PassageRecord::for_tests("本文。"))]
                .into_iter()
                .collect();
        let annotations: BTreeMap<String, Vec<Annotation>> = [(
            "doc".to_string(),
            vec![
                Annotation {
                    id: "a1".into(),
                    paragraph: Some(0),
                    body: "段落の注釈".into(),
                    text_sha256: "h1".into(),
                    created_at: 1_700_000_000,
                    author: Some("ci".into()),
                },
                Annotation {
                    id: "a2".into(),
                    paragraph: None,
                    body: "全体".into(),
                    text_sha256: "h2".into(),
                    created_at: 0,
                    author: None,
                },
            ],
        )]
        .into_iter()
        .collect();
        let bytes = snapshot_to_bytes(&sources, &annotations, 9);
        assert!(bytes.starts_with(SNAPSHOT_MAGIC));
        let (_, parsed, watermark) = snapshot_from_bytes(&bytes).unwrap();
        assert_eq!(watermark, 9);
        assert_eq!(parsed, annotations);

        let body = &bytes[..bytes.len() - 4];
        let flag = body.len() - 1;
        assert_eq!(body[flag], 0, "the last byte is a2's absent-author flag");
        let mut bad = body.to_vec();
        bad[flag] = 2;
        let crc = crate::crc32c::crc32c(&bad);
        bad.extend_from_slice(&crc.to_le_bytes());
        assert!(snapshot_from_bytes(&bad).is_none());
    }

    #[test]
    fn the_snapshot_is_s7_only_while_an_annotation_exists() {
        let dir = scratch_dir("annotations-format");
        let store = open(&dir);
        store.store(batch(&[("doc", "本文。")])).unwrap();
        let magic = |store: &PassageStore| {
            store.compact().unwrap();
            fs::read(dir.join("t.passages.bin")).unwrap()[..8].to_vec()
        };
        annotate(&store, "doc", None, "a1");
        assert_eq!(magic(&store), b"TAGURUS7");
        store.unannotate("a1").unwrap();
        assert_eq!(magic(&store), b"TAGURUS6");
    }
}
