//! Disk-backed `context` registry: the server-side lifecycle around the
//! library's `Context`. Disk is the source of truth — every `context` is
//! one image file (`{name}.ctx`, the bytes of `Context::to_bytes`) plus
//! a sidecar `{name}.meta.json` holding the routing description, the
//! cache policy flag, and a stats snapshot. The sidecar stays outside
//! the image on purpose: the image format remains a pure dump of the
//! network, and server metadata can evolve without bumping it.
//!
//! Memory is a cache over that truth, managed at whole-`context`
//! granularity — access locality is per 文脈 (a session works one
//! `context` for many queries), and a whole image loads in low
//! milliseconds. Contexts are registered cold at boot and loaded on
//! first touch; when the resident estimate of unpinned hot `contexts`
//! exceeds the cache budget, the least recently used are flushed and
//! dropped. Pinned `contexts` (glossaries and other always-hot 文脈)
//! load at boot, never count against the budget, and are never evicted.
//!
//! Durability: every acknowledged graph write is staged in the
//! `context`'s write-ahead log (fsynced, before it touches memory), so
//! a crash loses nothing — loading replays whatever the log holds
//! above the image's watermark. The periodic flusher, eviction, and
//! graceful shutdown still persist the image; the flush interval is
//! now just image-freshness cadence, not a loss window. Disabling the
//! WAL (`TAGURU_WAL=0`) restores the old posture: a crash loses at
//! most the writes since the last flush. Creation and metadata
//! changes persist immediately either way.
//!
//! Locking contract: the registry lock guards only the name → entry map
//! and is held just long enough to look up, insert, or remove; every
//! `context` sits behind its own entry lock. A caller clones the entry's
//! `Arc` and releases the registry immediately, so a slow operation on
//! one `context` never blocks the others. Locks here are parking_lot, not
//! std::sync: a panic while one is held unwinds without poisoning it, so
//! neither that `context` nor a sibling nor the registry itself bricks for
//! the rest of the process. Safety across the panic comes from the
//! write-ahead log, not the lock — a write is durable once it's staged
//! and fsynced there, before it ever touches memory, so a panic mid-write
//! loses at most the in-memory half of an update that the next load
//! replays past anyway. Groups (tiny, always-resident records) sit
//! behind one separate lock; the only operations that need both take
//! `groups` BEFORE `registry` — never the other way around.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use taguru::context::{AliasError, CompactionError, Context, LabelUsage, dead_ratio_of};
use taguru::deadline::{Deadline, DeadlineExceeded as SlotDeadlineExceeded};

use crate::api::evidence::rerank::{EvidenceReranker, RerankOutcome};
use crate::embedding::{EmbedPurpose, EmbeddingProvider, PassageVectorStore, VectorStore};
use crate::groups::{self, GroupRecord, GroupTable};
use crate::metrics::{ContextGaugeRow, GaugeSnapshot, Metrics, PerContextMetrics};
use crate::schema;
// Unused-looking from this file alone: hoisted here (rather than into
// each consumer) so `core_tests.rs`, `lifecycle.rs`, and `boot.rs`
// pick them up through their `use super::*`.
#[cfg(test)]
use crate::storage::{clear_persistence_fault, fail_persistence_ops_after, write_atomic_private};
use crate::storage::{
    commit_staged, lock_data_dir, offload, remove_persisted_file, stage_bytes, write_atomic,
};
use crate::wal::{self, WalOp};

#[path = "registry/associations.rs"]
mod associations;
#[path = "registry/boot.rs"]
mod boot;
#[path = "registry/changes.rs"]
mod changes;
#[path = "registry/concurrency.rs"]
mod concurrency;
#[path = "registry/context_io.rs"]
mod context_io;
#[path = "registry/core_tests.rs"]
#[cfg(test)]
mod core_tests;
#[path = "registry/embeddings.rs"]
mod embeddings;
#[path = "registry/engine.rs"]
mod engine;
#[path = "registry/gauges.rs"]
mod gauges;
#[path = "registry/group_ops.rs"]
mod group_ops;
#[path = "registry/lifecycle.rs"]
mod lifecycle;
#[path = "registry/meta_io.rs"]
mod meta_io;
#[path = "registry/owed_save.rs"]
mod owed_save;
#[path = "registry/passages.rs"]
mod passages;
#[path = "registry/paths.rs"]
mod paths;
#[path = "registry/replication.rs"]
mod replication;
#[path = "registry/retrieval_cache.rs"]
mod retrieval_cache;
#[path = "registry/search.rs"]
mod search;
#[path = "registry/semantic_cache.rs"]
mod semantic_cache;
#[path = "registry/terms.rs"]
mod terms;
#[path = "registry/test_support.rs"]
#[cfg(test)]
pub(crate) mod test_support;
#[path = "registry/wal_replay.rs"]
mod wal_replay;

pub use changes::{ChangeEvent, ChangeKind, ChangesOutcome};
pub use passages::{AnnotationWriteError, PassagesWriteError};

/// Whether a growing write passes the storage-quota gate itself or
/// rides an admission its caller already made. An import batch is
/// admitted once, before its first write (`ingest::apply_batch`): its
/// passage, associations, and aliases then each skip the gate, so a
/// batch is never refused halfway for crossing the ceiling its own
/// passage reached (#1212). The admission is a read,
/// not a reservation: imports of different sources running at once
/// into one `context` can each be admitted, so the ceiling can be
/// overshot by one source file per import in flight.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuotaGate {
    Check,
    Admitted,
}

pub(crate) use boot::refuse_unusable_hydration;
pub(crate) use concurrency::{Semaphore, dispatch_chunks_concurrently, parallel_map};
#[allow(unused_imports)] // consumed by the taguru-code binary only
pub(crate) use meta_io::stems_named;
use meta_io::{MetaFile, read_meta_file, readable_meta_file, save_files, write_meta};
pub(crate) use meta_io::{ScannedMeta, read_scanned_meta};
pub(crate) use meta_io::{
    context_files, merge_shipped_sidecar, schema_digest_in, schema_digest_of,
};
use owed_save::OwedSave;
use paths::wal_lane_bytes;
#[cfg(test)]
pub(crate) use wal_replay::force_write_rejection_at_op;
// Consumed by taguru-code's sync only; the server binaries never derive an id.
#[allow(unused_imports)]
pub(crate) use paths::derived_context_id;
#[cfg(test)]
pub(crate) use paths::name_from_stem;
pub(crate) use paths::{
    HYDRATING_MARKER_EXTENSION, IMPORT_MARKER_EXTENSION, ImportMarker, bm25_path,
    deleted_marker_path, file_stem, hydrating_marker_path, image_path, import_marker_path,
    import_marker_paths, is_context_id, meta_path, mint_context_id, passages_path,
    passages_wal_path, pvectors_path, schema_corrupt_path, schema_path, sources_path, vectors_path,
    wal_path,
};
pub(crate) use replication::{Busy, Incarnation, Registration};
pub(crate) use retrieval_cache::{CachedRetrieval, RetrievalKey};
pub(crate) use semantic_cache::{SemanticFill, SemanticServe};
pub(crate) use terms::{passage_terms, spelled_passage_terms};
use wal_replay::{applied_count, apply_in_order, replay_wal_guarded};
// Unused-looking from this file alone: hoisted here so `core_tests.rs`
// and `engine.rs`'s `mod tests` pick them up through `use super::*`.
#[cfg(test)]
use wal_replay::{apply_op, replay_op};

/// Server-side metadata for one `context`: the prose half of the routing
/// directory plus the cache policy flag. `PartialEq` backs
/// [`AppState::update_meta`]'s changed-check: only a PATCH that
/// actually changed something bumps the config revision.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextMeta {
    /// What this 文脈 covers, written by whoever creates the `context`
    /// (typically the ingesting LLM). Routing quality depends on it, so
    /// the directory serves it next to stats that cannot go stale.
    pub description: String,
    /// Pinned `contexts` stay resident regardless of cache pressure — for
    /// small, always-hot `contexts` like glossaries.
    pub pinned: bool,
    /// Per-`context` fuzzy-entry floor for resolve; `None` means the
    /// library default (0.3). Lower admits more distant near-miss
    /// spellings, higher keeps entry strict. Re-applied to the `context`
    /// on every load, since the image itself carries no config.
    pub dice_floor: Option<f64>,
    /// Per-`context` floor for the semantic entry tier (cosine over
    /// glosses); `None` means the calibrated default (0.35). Same
    /// tuning story as `dice_floor`: config lives in the sidecar, never
    /// in the image.
    pub semantic_floor: Option<f32>,
}

/// Mechanically derived "what is this `context` about" numbers. Served by
/// the routing directory so an LLM can pick a `context` without anything
/// being loaded or scanned per request; unlike the prose description,
/// these are recomputed from the network itself and cannot drift.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextStats {
    pub associations: usize,
    pub concepts: usize,
    pub labels: usize,
    pub sources: usize,
    pub footprint_bytes: usize,
    /// Live count of edges with `count == 0` — dead weight `compact`
    /// would shed right now. See [`Context::dead_edges`] for how this
    /// differs from the one-time `CompactionStats::dead_edges`.
    pub dead_edges: usize,
    /// Live count of attribution records unlinked from every chain but
    /// not yet reclaimed by compaction.
    pub dead_attributions: usize,
    /// Lower-bound count of arena bytes occupied by removed aliases'
    /// spellings — see [`Context::arena_slack`] for why it is a lower
    /// bound.
    pub arena_slack: usize,
    /// Live count of edges carrying weight no named source explains —
    /// see [`Context::unsourced_summary`].
    pub unsourced_edges: usize,
    /// Total unsourced weight (absolute value, summed across
    /// `unsourced_edges`) — see [`Context::unsourced_summary`].
    pub unsourced_weight: f64,
    /// Most connected concepts with their degree, most connected first.
    /// Same `{label, count}` shape as `describe`'s `as_subject`/`as_object`.
    #[serde(deserialize_with = "deserialize_top_concepts")]
    pub top_concepts: Vec<LabelUsage>,
    /// The first labels of the relation vocabulary (capped; the full
    /// list is at `GET /contexts/{id}/labels`).
    pub label_sample: Vec<String>,
}

/// Accepts both the current `{label, count}` object shape and the
/// pre-#36 `[name, count]` tuple shape, so a `.meta.json` sidecar
/// written before the shape change still loads its saved description,
/// policy, and usage counters instead of a corrupt-sidecar fallback to
/// `MetaFile::default()`.
fn deserialize_top_concepts<'de, D>(deserializer: D) -> Result<Vec<LabelUsage>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entry {
        Object(LabelUsage),
        Tuple(String, usize),
    }
    Vec::<Entry>::deserialize(deserializer).map(|entries| {
        entries
            .into_iter()
            .map(|entry| match entry {
                Entry::Object(usage) => usage,
                Entry::Tuple(label, count) => LabelUsage { label, count },
            })
            .collect()
    })
}

impl ContextStats {
    /// How many concepts the mechanical "what is this `context` about"
    /// summary carries into the routing directory and the
    /// `.meta.json` sidecar. Enough to characterise a `context` at a
    /// glance without turning the directory response into a second
    /// graph dump — the directory is a routing aid, not a query
    /// surface. NOT freely retunable: this value rides the PERSISTED
    /// sidecar (`top_concepts`, above), so raising it leaves every
    /// `context` written before the change reporting the old count
    /// until its next flush, and lowering it silently truncates on
    /// the next save. A change here is a sidecar-format change, not a
    /// tuning knob.
    const TOP_CONCEPTS: usize = 10;
    /// How much of the relation-label vocabulary the directory
    /// samples. A sample, not the vocabulary: `GET
    /// /contexts/{id}/labels` is the complete, authoritative view
    /// (`label_sample`'s own field doc says as much), and this exists
    /// so an ingester can eyeball spelling drift without a second
    /// request. Rides the persisted sidecar exactly like
    /// `TOP_CONCEPTS` above, with the same consequence for changing
    /// it.
    const LABEL_SAMPLE: usize = 50;

    fn of(context: &Context) -> Self {
        let (unsourced_edges, unsourced_weight) = context.unsourced_summary();
        Self {
            associations: context.association_count(),
            concepts: context.concept_count(),
            labels: context.label_count(),
            sources: context.source_count(),
            footprint_bytes: context.footprint(),
            dead_edges: context.dead_edges(),
            dead_attributions: context.dead_attributions(),
            arena_slack: context.arena_slack(),
            unsourced_edges,
            unsourced_weight,
            top_concepts: context
                .top_concepts(Self::TOP_CONCEPTS)
                .into_iter()
                .map(|(name, degree)| LabelUsage {
                    label: name.to_string(),
                    count: degree,
                })
                .collect(),
            label_sample: context
                .label_sample(Self::LABEL_SAMPLE)
                .into_iter()
                .map(String::from)
                .collect(),
        }
    }

    /// Fraction of associations that are currently dead weight — the
    /// same formula [`Context::dead_ratio`] uses, so a hot `context`
    /// (recomputed live) and a cold one (this cached snapshot) can
    /// never disagree about it.
    pub fn dead_ratio(&self) -> f64 {
        dead_ratio_of(self.dead_edges, self.associations)
    }
}

/// Cumulative usage counters for one `context` — the "is this `context`
/// earning its keep" numbers the directory serves. `reads` counts the
/// retrieval operations (resolve, describe, query, activate, recall,
/// explore, passage search/lookup), `empty_reads` the subset that
/// matched nothing, `writes` the data mutations. The two failure modes
/// of a memory read differently: a `context` nobody reads was never
/// CHOSEN (description/routing problem), while a high empty share
/// means it gets chosen but cannot ANSWER (coverage problem).
///
/// Advisory data, deliberately outside the WAL guarantee: counters
/// live in memory and reach the sidecar when the `context` flushes for
/// other reasons, plus one sweep at graceful shutdown — a crash loses
/// the increments since then, and reads never cause disk writes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextUsage {
    pub reads: u64,
    pub empty_reads: u64,
    pub writes: u64,
    /// Unix seconds of the most recent read / write; 0 = never.
    pub last_read_epoch: u64,
    pub last_write_epoch: u64,
}

/// Change counters for one `context` — the "has anything changed since I
/// last looked" token a retrieval cache keys on. Three counters rather
/// than one because the lanes invalidate independently: passage-search
/// results do not change on graph writes and graph reads do not change
/// on passage writes, so a consumer watches the counters it depends on
/// and compares for EQUALITY (never order across restarts).
///
/// - `graph`: applied graph write ops (associations, aliases,
///   retractions). Not `wal_seq`: that freezes with the WAL disabled
///   and rolls back on partial-batch bookkeeping, while this counts
///   what actually applied.
/// - `passages`: the passage log watermark (stores and retractions).
/// - `config`: server-side configuration that changes how requests are
///   answered — metadata updates (description, pin, floors) and
///   embedding refreshes that published something.
///
/// Guarantees: within one process every read is live and strictly
/// monotonic across changes; across a clean shutdown the persisted
/// values are exact. Across a crash a cold `context` can briefly serve a
/// lagging value until its first load catches the graph counter up to
/// the WAL replay — the same posture as the cold stats snapshot — and
/// a cache that outlives the process must treat a server restart (and
/// a delete-recreate of the same name) as invalidation: values can
/// repeat with different content there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextRevision {
    pub graph: u64,
    pub passages: u64,
    pub config: u64,
}

/// Lock-free mirror of [`ContextUsage`]: bumped on the request path
/// with relaxed atomics — counting a read must never queue behind a
/// writer holding the entry lock — and snapshotted for the directory
/// and the sidecar.
#[derive(Default)]
struct UsageCounters {
    reads: AtomicU64,
    empty_reads: AtomicU64,
    writes: AtomicU64,
    last_read_epoch: AtomicU64,
    last_write_epoch: AtomicU64,
}

impl UsageCounters {
    fn seeded(usage: &ContextUsage) -> Self {
        Self {
            reads: AtomicU64::new(usage.reads),
            empty_reads: AtomicU64::new(usage.empty_reads),
            writes: AtomicU64::new(usage.writes),
            last_read_epoch: AtomicU64::new(usage.last_read_epoch),
            last_write_epoch: AtomicU64::new(usage.last_write_epoch),
        }
    }

    fn snapshot(&self) -> ContextUsage {
        ContextUsage {
            reads: self.reads.load(Ordering::Relaxed),
            empty_reads: self.empty_reads.load(Ordering::Relaxed),
            writes: self.writes.load(Ordering::Relaxed),
            last_read_epoch: self.last_read_epoch.load(Ordering::Relaxed),
            last_write_epoch: self.last_write_epoch.load(Ordering::Relaxed),
        }
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// One row of `GET /contexts` — the routing directory an LLM client
/// reads to decide which `context` to search, skills-style: a name, the
/// prose description, and the mechanical stats that keep it honest.
/// Stats are live for loaded `contexts` and the last saved snapshot for
/// cold ones.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectoryEntry {
    /// The `context`'s id (a server-minted UUID, ADR 0045) — the value
    /// every `/contexts/{id}/…` path takes. #957 named this column
    /// `id` while it still carried the name; #964 makes it the real id
    /// and returns the display name as its own `name` column.
    pub id: String,
    /// The display name — free-form and NOT unique (issue #961
    /// decision 1); rows sort by `(name, id)`.
    pub name: String,
    pub description: String,
    pub pinned: bool,
    pub loaded: bool,
    /// Per-`context` fuzzy-entry floor; null means the default (0.3).
    pub dice_floor: Option<f64>,
    /// Per-`context` semantic floor; null means the default (0.35).
    pub semantic_floor: Option<f32>,
    pub stats: ContextStats,
    pub usage: ContextUsage,
    /// Change counters a retrieval cache keys on — see
    /// [`ContextRevision`] for what each counts and what equality
    /// guarantees. `serde(default)` so a router merging rows from an
    /// older shard reads zeros instead of refusing the row.
    #[serde(default)]
    pub revision: ContextRevision,
    /// `off`/`warn`/`strict`, echoed read-only from the installed
    /// schema's own `mode` field (ADR 0009 §7.1) so a client can route
    /// without a second `GET /schema` call — `null` for a `context` that
    /// never installed one, exactly like `GET /schema`'s own 404
    /// distinguishes the two states (never a bare `"off"` standing in
    /// for "no document"). Also `null`, transiently, for a schema
    /// recorded but not yet locally resolved (a replica mid-hydration,
    /// a rename's freshly registered entry) — the same lag posture
    /// `loaded` already has for the image itself. `serde(default)` like
    /// `revision` above, for the same older-shard-merge reason.
    #[serde(default)]
    pub schema_mode: Option<String>,
}

/// Whether a `context`'s network is resident. Cold entries keep only
/// their metadata and stats snapshot in memory. Deleted is the
/// tombstone [`AppState::delete`] leaves for anyone who cloned the
/// entry's `Arc` out of the registry before the removal — the
/// flusher's and evictor's snapshots, a looked-up handle racing the
/// delete. Whoever takes the entry lock next must treat the `context`
/// as gone: a stale flush that still saw `Hot` here used to recreate
/// the files of a deleted `context`, resurrecting it on the next boot.
enum Slot {
    Hot(Box<Context>),
    Cold,
    Deleted,
}

pub struct Entry {
    /// The `context`'s id (ADR 0045): the UUID minted at create, and
    /// the stem every file in its family sits under. Immutable for
    /// the entry's whole life — the one identity a rename never
    /// touches — so path derivation needs no lock.
    id: String,
    incarnation: Incarnation,
    inner: RwLock<EntryInner>,
    /// Set on every write; cleared by a flush the moment it CLAIMS the
    /// entry — under `inner`, before the image is staged, not after it
    /// commits. Only ever changed while `inner` is write-locked; the
    /// atomic just lets the flusher skip clean entries without locking
    /// them. A write that lands while a flush stages its bytes re-sets
    /// the flag under the same lock, so it flushes into an image of its
    /// own next tick — the reason clearing early loses nothing, WAL on
    /// or off. The window this opens — `dirty` clear but the bytes not
    /// yet on disk — is covered by `flushing`.
    dirty: AtomicBool,
    /// A flush is staging this entry right now: set at claim (under
    /// `inner`, alongside clearing `dirty`) and released when the flush
    /// ends. Two jobs. It dedups flushers — a concurrent `flush_dirty`
    /// (a tick against the shutdown flush) skips an entry already in
    /// flight instead of staging the same image twice. And it fences a
    /// racing eviction: because the claim clears `dirty`, an evict that
    /// locks mid-stage would read "clean" and drop the entry, losing a
    /// write that (with the WAL off) lives nowhere else — so eviction
    /// saves on `dirty || flushing`, and this flag is what stays true
    /// across the staging window `dirty` no longer marks.
    flushing: AtomicBool,
    /// Logical timestamp of the last operation, for LRU eviction.
    last_touch: AtomicU64,
    /// The vector sidecar, held after first use so the semantic
    /// fallback never re-reads a many-megabyte file per query. Replaced
    /// by refresh, cleared by eviction unless `vectors_save` is still
    /// owed, and counted against the cache budget. Lock order: `inner`
    /// before `vectors`, never the reverse.
    vectors: Mutex<Option<Arc<VectorStore>>>,
    /// The vector sidecar's last failed load, while it is being
    /// remembered — `passages_load_failure`'s counterpart, so a
    /// transient disk hiccup at load time quarantines and later
    /// retries (`AppState::entry_vectors`) instead of caching an empty
    /// store into `vectors` above for the rest of this residency
    /// (issue #677 item 3). Only ever locked while `vectors` is held
    /// (or alone), so it adds no lock-order edge.
    vectors_load_failure: Mutex<Option<std::time::Instant>>,
    /// Serializes whole gloss-embedding refreshes — the same reason as
    /// `passage_refresh` below: a diff computed outside the entry lock
    /// (provider round trips can take seconds) races on which of two
    /// overlapping refreshes' provider calls lands first, not on which
    /// one read the newer gloss. Held for the whole refresh, not just
    /// the merge, so a slower refresh of an older gloss can never
    /// finish after — and clobber — a faster refresh of a newer one.
    vectors_refresh: Mutex<()>,
    vectors_save: OwedSave,
    glosses_embed_owed: AtomicBool,
    /// The passage store, resident after first use (see
    /// [`crate::passages::PassageStore`]) and counted against the cache
    /// budget like `vectors`. Lock order: `inner` (the tombstone fence,
    /// held SHARED for a passage operation's whole run) → `passages` →
    /// `vectors`; the fence means files for a name are only touched
    /// while a delete cannot be planting its tombstone.
    passages: Mutex<Option<Arc<crate::passages::PassageStore>>>,
    /// The resident BM25 paragraph index — derived from `passages`,
    /// rebuilt from a store snapshot whenever missing or tombstone-
    /// heavy, dropped on eviction. Lock rule: acquire this only AFTER
    /// every passage-store lock is released (holding `bm25` while
    /// READING the store is fine and is how a build works; the reverse
    /// nesting would deadlock against it). A search holds its read
    /// guard (`registry::search::AppState::bm25_index`) for its whole
    /// run, lanes included — not just the lookup — so eviction's
    /// `bm25.write().take()` (`engine::AppState::evict_entry`) blocks
    /// on it rather than snatching the index out from under a search
    /// the tombstone fence alone does not exclude (that fence only
    /// keeps out `Slot::Deleted`, and eviction leaves the slot `Cold`).
    bm25: RwLock<Option<crate::bm25::Bm25Index>>,
    /// Set when the resident index diverges from its `{stem}.bm25.bin`
    /// sidecar (a build, a repair, an in-place update); the flush tick
    /// persists and clears it, eviction saves best-effort. The sidecar
    /// spares the next residency a full re-tokenization — it is still
    /// derived data, so a failed save only warns.
    bm25_dirty: AtomicBool,
    /// The paragraph vector sidecar, resident after first use — the
    /// vector lane's mirror of `vectors`, in its own slot so resolve's
    /// small hot gloss store never shares a fate with this big one.
    passage_vectors: Mutex<Option<Arc<PassageVectorStore>>>,
    passage_vectors_save: OwedSave,
    /// `vectors_load_failure`'s mirror for `passage_vectors` — see that
    /// field's doc.
    passage_vectors_load_failure: Mutex<Option<std::time::Instant>>,
    vectors_replaced_at: Mutex<Option<std::time::Instant>>,
    /// Set when a passage store/retract lands, cleared when a passage
    /// embedding refresh claims it — the auto-refresh ticker's signal
    /// (passage writes do not mark the GRAPH dirty, so the flush list
    /// alone would miss passage-only activity).
    passages_embed_dirty: AtomicBool,
    /// Serializes whole passage-embedding refreshes: the ticker and
    /// the HTTP endpoint can fire concurrently, each computes offline
    /// for seconds, and an unserialized OLDER run would publish (and
    /// persist) its sidecar over a newer one's on the way out. The
    /// loser of this lock re-diffs against the winner's hashes and
    /// no-ops.
    passage_refresh: Mutex<()>,
    /// Serializes whole renames of this `context`: the name swap and
    /// sidecar write (under `inner`) and the index move (under the
    /// registry lock) are two critical sections, and the entry-before-
    /// registry ban means no single guard can span both. Unserialized,
    /// rename A (x → b) could swap the name, rename B (b → c) could
    /// then run whole — finding no `b` row to unindex yet — and A's
    /// late index move would re-add `b`: the listing would show the
    /// `context` twice, under its real name and a stale one. Lock
    /// order: this → `inner` (released) → the registry; nothing takes
    /// this while holding either.
    rename: Mutex<()>,
    /// Usage counters (see [`ContextUsage`]). `usage_dirty` marks
    /// increments the sidecar has not seen yet, so the shutdown sweep
    /// skips the `contexts` nobody touched.
    usage: UsageCounters,
    usage_dirty: AtomicBool,
    /// The passage store's last failed load, while it is being
    /// remembered — [`EntryInner::load_failure`]'s counterpart for the
    /// passage side, which caches its store in `passages` rather than
    /// the slot. Only ever locked while `passages` is held (or alone
    /// by the test aging helper), so it adds no lock-order edge.
    passages_load_failure: Mutex<Option<(std::time::Instant, String)>>,
    /// Serializes the storage-quota admission with the passage store
    /// it admits (issue #136). Passage stores run under the SHARED
    /// tombstone fence — concurrent with each other by design — so
    /// without this, two stores could read the same pre-write usage,
    /// both pass the quota gate, and only then serialize at the
    /// store's own writer mutex, already past the gate. The graph
    /// gate has no such gap: `logged_write` checks under the entry's
    /// EXCLUSIVE lock. Taken after the fence (a new lock-order edge
    /// with no cycle: nothing takes the fence after this), released
    /// once the append settles — the derived-index refresh needs no
    /// admission.
    passages_admission: Mutex<()>,
    /// [`ContextRevision::passages`]'s live value: the passage log
    /// watermark. An atomic, not an `EntryInner` field, because the
    /// passage mutators run under the SHARED tombstone fence (a read
    /// lock on `inner`) and cannot write through it. Advanced with
    /// `fetch_max` — store batches finish out of order, and a stale
    /// watermark read must never overwrite a newer one.
    passage_revision: AtomicU64,
    evicted_passage_seq: AtomicU64,
    /// Advanced by every annotation write (#1208) and keyed into the
    /// passage-search cache, apart from [`Self::passage_revision`]: the
    /// log watermark would also publish a concurrent passage write whose
    /// BM25 refresh has not landed. In memory only, like the cache.
    annotation_revision: AtomicU64,
    /// Snapshot of this `context`'s non-WAL on-disk bytes — written by
    /// [`AppState::refresh_entry_disk_usage`] on every flush sweep and
    /// before every graph WAL truncation, read by
    /// `gauge_snapshot` (so a scrape never stats the data directory)
    /// and by the storage-quota gates (so a growth write never does
    /// either). Zeros until the first sweep — boot runs one when the
    /// per-`context` gauges are on or any storage ceiling is declared;
    /// with neither reader, they stay zeros, unread.
    disk: Mutex<ContextDiskUsage>,
    /// Whether the files a lazy bucket boot fetched are on this entry's
    /// books yet; see [`AppState::count_hydrated_family`].
    hydrated_family_counted: AtomicBool,
    /// Schema violations this `context`'s writes have hit since this
    /// entry was created (#388, S10 of #218's ADR 0009 split §15) —
    /// `AppState::note_schema_check`'s per-`context` half of
    /// `taguru_schema_checks_total`, read into `ContextGaugeRow` only
    /// under `TAGURU_METRICS_PER_CONTEXT`. Deliberately not
    /// `ContextUsage`: that struct rides the sidecar and `GET
    /// /contexts`'s wire shape, and this is metrics-only bookkeeping —
    /// it resets on restart (an honest Prometheus counter reset, not a
    /// wire-format concern) and is never persisted.
    schema_violations: AtomicU64,
    /// The change feed's bounded event ring (#422) — runtime state
    /// like `schema_violations`, never persisted: a restart (or this
    /// entry being dropped by a delete) mints a fresh ring epoch, and
    /// old cursors answer `stale_cursor` honestly instead of
    /// pretending continuity. Lock order: writers take this INSIDE
    /// `inner` (write for graph ops, the shared tombstone fence for
    /// passage ops); nothing takes `inner` while holding it.
    changes: Mutex<changes::ChangeRing>,
}

/// On-disk bytes for the file families a scrape cannot afford to stat
/// (issue #137), grouped the way `taguru_context_disk_bytes` labels
/// them. The WAL lanes are deliberately absent: `EntryInner::wal_bytes`
/// and `passages_wal_bytes` already track those live, and a second
/// bookkeeper for the same number would drift from the first.
///
/// [`AppState::storage_quota_excess`] (`engine.rs`) folds this
/// struct's three lanes back together with the two live WAL fields
/// into the same five-lane total
/// [`crate::metrics::ContextGaugeRow::disk_total_bytes`] computes
/// from `ContextGaugeRow`'s own five separately-named fields.
/// Deliberately two independent operand types, not one
/// shared helper: this struct is private to `registry` and omits the
/// WAL lanes by design (see above), while `ContextGaugeRow` is a
/// public metrics type that carries all five as its own fields; a
/// shared sum would either leak this struct's shape across the
/// module boundary or make `crate::metrics` depend on registry
/// internals. `engine.rs`'s
/// `storage_quota_used_is_the_exact_five_lane_sum` test is the
/// enforced cross-check that the two independent five-term sums
/// cannot silently drift apart.
#[derive(Debug, Clone, Copy, Default)]
struct ContextDiskUsage {
    image_bytes: u64,
    /// Current only while the passage store is not resident; see
    /// [`Entry::passages_disk_bytes`].
    passages_bytes: u64,
    /// Meta + sources + gloss vectors + passage vectors + BM25 +
    /// schema, summed.
    sidecar_bytes: u64,
}

#[derive(Clone, Copy)]
struct LoadedLogTail {
    seq: u64,
    wal_seq_at_load: u64,
}

#[derive(Clone, Copy)]
struct LogResetOwed {
    saved_seq: u64,
    saved_image: crate::ship::FileSig,
}

impl EntryInner {
    fn last_logged_seq(&self) -> u64 {
        match self.loaded_log_tail {
            Some(tail) if tail.wal_seq_at_load == self.wal_seq => tail.seq,
            _ => self.wal_seq.saturating_sub(1),
        }
    }
}

impl Entry {
    fn stored_width(&self, width: usize) -> StoredWidth {
        StoredWidth {
            width,
            replaced_at: *self.vectors_replaced_at.lock(),
        }
    }

    fn note_replaced_vectors(&self) {
        *self.vectors_replaced_at.lock() = Some(std::time::Instant::now());
    }

    #[allow(clippy::too_many_arguments)] // every cold-load/register call site, not an API
    fn new(
        id: String,
        incarnation: Incarnation,
        name: String,
        meta: ContextMeta,
        stats: ContextStats,
        slot: Slot,
        wal_bytes: u64,
        passages_wal_bytes: u64,
        usage: ContextUsage,
        revision: ContextRevision,
        schema_digest: Option<String>,
        schema: Option<Arc<crate::schema::InstalledSchema>>,
    ) -> Self {
        Self {
            id,
            incarnation,
            inner: RwLock::new(EntryInner {
                name,
                meta,
                stats,
                slot,
                wal_seq: 1,
                loaded_log_tail: None,
                log_reset_owed: None,
                graph_revision: revision.graph,
                // Every constructor seeds from a sidecar (or create's
                // zeros) sitting beside the image it describes, so
                // the published value starts equal to the live one.
                published_graph_revision: revision.graph,
                publish_unsynced: false,
                config_revision: revision.config,
                cache_identity: next_cache_identity(),
                wal_bytes,
                passages_wal_bytes,
                counted_bytes: 0,
                load_failure: None,
                image_generation: 0,
                schema_digest,
                schema,
            }),
            dirty: AtomicBool::new(false),
            flushing: AtomicBool::new(false),
            last_touch: AtomicU64::new(0),
            vectors: Mutex::new(None),
            vectors_load_failure: Mutex::new(None),
            vectors_refresh: Mutex::new(()),
            vectors_save: OwedSave::default(),
            glosses_embed_owed: AtomicBool::new(false),
            passages: Mutex::new(None),
            bm25: RwLock::new(None),
            bm25_dirty: AtomicBool::new(false),
            passage_vectors: Mutex::new(None),
            passage_vectors_save: OwedSave::default(),
            passage_vectors_load_failure: Mutex::new(None),
            vectors_replaced_at: Mutex::new(None),
            passages_embed_dirty: AtomicBool::new(false),
            passage_refresh: Mutex::new(()),
            rename: Mutex::new(()),
            usage: UsageCounters::seeded(&usage),
            usage_dirty: AtomicBool::new(false),
            passages_load_failure: Mutex::new(None),
            passages_admission: Mutex::new(()),
            passage_revision: AtomicU64::new(revision.passages),
            evicted_passage_seq: AtomicU64::new(0),
            annotation_revision: AtomicU64::new(0),
            disk: Mutex::new(ContextDiskUsage::default()),
            hydrated_family_counted: AtomicBool::new(false),
            schema_violations: AtomicU64::new(0),
            changes: Mutex::new(changes::ChangeRing::default()),
        }
    }

    /// The Cold-slot constructor every register-from-sidecar path
    /// shares: boot's hydrator registration and `scan_data_dir`
    /// (`boot.rs`), and `replica_register` (`replication.rs`). All
    /// three land a `Cold` slot seeded straight from
    /// [`read_meta_file`]'s [`MetaFile`], so they cannot disagree
    /// about which sidecar field feeds which entry field. `id` and
    /// `name` are passed resolved rather than read from the file —
    /// the caller owns the fallback posture for a sidecar that lacks
    /// them (see `scan_data_dir`), so the sidecar's own copies are
    /// deliberately dropped here. `wal_bytes`/`passages_wal_bytes`
    /// are the caller's own measurement ([`wal_lane_bytes`] for the
    /// path that stats, `0` for the two that register from a meta
    /// alone with no family local yet), and `schema` is `None` for
    /// every path whose family is not yet known to be local —
    /// `ensure_hot` resolves it lazily on first load.
    fn cold_from_meta(
        id: String,
        name: String,
        meta_file: MetaFile,
        wal_bytes: u64,
        passages_wal_bytes: u64,
        schema: Option<Arc<crate::schema::InstalledSchema>>,
    ) -> Self {
        let MetaFile {
            id: _,
            name: _,
            meta,
            stats,
            usage,
            revision,
            schema_digest,
        } = meta_file;
        Self::new(
            id,
            Incarnation::default(),
            name,
            meta,
            stats,
            Slot::Cold,
            wal_bytes,
            passages_wal_bytes,
            usage,
            revision,
            schema_digest,
            schema,
        )
    }

    /// The three revision counters as one [`ContextRevision`] — the
    /// shape the directory serves and the sidecar persists. Takes the
    /// caller's `inner` guard (read or write) so every snapshot is
    /// consistent with whatever that caller is about to publish.
    fn revision_snapshot(&self, inner: &EntryInner) -> ContextRevision {
        ContextRevision {
            graph: inner.graph_revision,
            passages: self.passage_revision.load(Ordering::Relaxed),
            config: inner.config_revision,
        }
    }

    /// [`Self::revision_snapshot`] with `graph` overridden — for the
    /// callers whose `graph` must name a value other than `inner`'s
    /// current one (`flush_entry`'s staging-time capture,
    /// [`Self::sidecar_revision`]'s published value): `passages`/`config`
    /// never live in the image bytes, so reading them fresh here is
    /// still exactly right.
    fn revision_snapshot_with_graph(&self, inner: &EntryInner, graph: u64) -> ContextRevision {
        ContextRevision {
            graph,
            ..self.revision_snapshot(inner)
        }
    }

    /// The revision a sidecar write that publishes NO image should
    /// persist — every `write_meta` caller except an image publish
    /// (rename, `update_meta`, `put_schema`, a config bump, the usage
    /// sweep). With the WAL on that is simply the live snapshot: a
    /// write the image does not hold yet still has its WAL record,
    /// which the next load replays to earn the credit back. With the
    /// WAL off nothing records such a write, so the sidecar's `graph`
    /// must stay at what the published image actually reflects
    /// ([`EntryInner::published_graph_revision`]) — persisting the live
    /// value would claim writes a crash right after loses, and nothing
    /// ever floors that claim back down (the same hazard
    /// `flush_entry`'s staged capture closes for its own write).
    fn sidecar_revision(&self, inner: &EntryInner, wal_enabled: bool) -> ContextRevision {
        if wal_enabled {
            self.revision_snapshot(inner)
        } else {
            self.revision_snapshot_with_graph(inner, inner.published_graph_revision)
        }
    }

    /// The entry's write lock, or `None` if a delete beat the caller to
    /// it — a handle that predates the removal must not touch the files
    /// the delete just removed, let alone recreate them. This and its
    /// read-only sibling [`Entry::read_unless_deleted`] are the two
    /// sanctioned ways to fence a lookup against a concurrent delete;
    /// most post-lookup call sites go through one of them. The rest
    /// take `self.inner` directly and are responsible for their own
    /// tombstone-safety, which in every current caller comes from one
    /// of: matching `Slot` inline and handling `Deleted` itself (e.g.
    /// `read_context`, `describe_entry`, the eviction sweep), being the
    /// side that plants the tombstone in the first place (`delete`,
    /// replica deregistration), holding an entry the caller already
    /// owns exclusively (a rename's freshly-inserted destination, a
    /// drained rename source), or running at boot before the listener
    /// binds (`preload_pinned`).
    #[allow(clippy::readonly_write_lock)] // some callers lock purely for exclusion
    fn lock_unless_deleted(&self) -> Option<parking_lot::RwLockWriteGuard<'_, EntryInner>> {
        let guard = self.inner.write();
        (!matches!(guard.slot, Slot::Deleted)).then_some(guard)
    }

    /// The read half of the tombstone fence: passage operations hold
    /// this SHARED guard for their whole run — concurrent with graph
    /// reads and with each other, but correctly serialized against
    /// [`AppState::delete`], whose exclusive lock plants the tombstone.
    /// Whichever side locks first wins cleanly: a fence taken first
    /// makes the delete wait; a tombstone planted first turns the
    /// operation into a no-op instead of a file resurrection.
    fn read_unless_deleted(&self) -> Option<parking_lot::RwLockReadGuard<'_, EntryInner>> {
        let guard = self.inner.read();
        (!matches!(guard.slot, Slot::Deleted)).then_some(guard)
    }

    fn upgradable_unless_deleted(
        &self,
    ) -> Option<parking_lot::RwLockUpgradableReadGuard<'_, EntryInner>> {
        let guard = self.inner.upgradable_read();
        (!matches!(guard.slot, Slot::Deleted)).then_some(guard)
    }

    /// Bytes the cached vector sidecar holds resident — zero when none
    /// is loaded. The cache budget and the gauges count it the same way.
    fn vectors_footprint(&self) -> usize {
        self.vectors
            .lock()
            .as_ref()
            .map(|store| store.footprint())
            .unwrap_or(0)
    }

    /// Bytes the resident passage store holds — zero while cold.
    fn passages_footprint(&self) -> usize {
        self.passages
            .lock()
            .as_ref()
            .map(|store| store.footprint())
            .unwrap_or(0)
    }

    /// Bytes the resident BM25 index holds — zero while cold.
    fn bm25_footprint(&self) -> usize {
        self.bm25
            .read()
            .as_ref()
            .map(|index| index.footprint())
            .unwrap_or(0)
    }

    /// Bytes the resident paragraph vectors hold — zero while cold.
    fn passage_vectors_footprint(&self) -> usize {
        self.passage_vectors
            .lock()
            .as_ref()
            .map(|store| store.footprint())
            .unwrap_or(0)
    }

    fn unsaved_vectors_footprint(&self) -> usize {
        let mut bytes = 0;
        if self.vectors_save.is_owed() {
            bytes += self.vectors_footprint();
        }
        if self.passage_vectors_save.is_owed() {
            bytes += self.passage_vectors_footprint();
        }
        bytes
    }

    /// Every non-graph cache lane this entry holds resident, summed —
    /// the cached vector sidecar, the passage store, the BM25 index,
    /// and the paragraph vectors. Always these four together:
    /// [`AppState::enforce_budget`]'s eviction sweep and
    /// `AppState::gauge_snapshot`'s residency gauge must agree on what
    /// "cached bytes" means, or a `context` can read over budget to one
    /// and under to the other. The graph footprint is deliberately NOT
    /// folded in here — the two callers hold it differently (summed
    /// into the sweep's threshold, reported as its own series by the
    /// gauge). Zero for a fully cold entry.
    fn cache_footprint(&self) -> usize {
        self.vectors_footprint()
            + self.passages_footprint()
            + self.bm25_footprint()
            + self.passage_vectors_footprint()
    }

    /// The passage family's on-disk bytes: read from the resident store
    /// when one is loaded, otherwise the cached values — `cold_log`
    /// and the disk snapshot's `passages_bytes` — the boot scan or the
    /// last eviction left behind. `cold_log` is a plain parameter
    /// rather than `&EntryInner` on purpose:
    /// `AppState::gauge_snapshot` drops its `inner` guard before it
    /// reaches this call, and taking `&EntryInner` would silently
    /// re-extend that guard across the `passages` lock below.
    fn passages_disk_bytes(&self, cold_log: u64) -> crate::passages::PassagesDiskBytes {
        let resident = self
            .passages
            .lock()
            .as_ref()
            .map(|store| store.disk_bytes());
        resident.unwrap_or_else(|| crate::passages::PassagesDiskBytes {
            snapshot: self.disk.lock().passages_bytes,
            log: cold_log,
        })
    }
}

struct EntryInner {
    /// The `context`'s display name (ADR 0045): a free string, not
    /// unique (issue #961 decision 1), mutable under this lock — a
    /// rename is now just this field, its sidecar write, and the name
    /// index ([`ContextTable::by_name`]) moving one id between sets.
    name: String,
    meta: ContextMeta,
    stats: ContextStats,
    slot: Slot,
    /// The next WAL sequence number this `context` hands out. Sequences
    /// start at 1 — watermark 0 means "nothing logged is reflected".
    /// Plain u64, not atomic: every touch happens under this entry's
    /// write lock (append and flush both hold it). Meaningful while
    /// hot; a cold load recomputes it from the replay's tail.
    wal_seq: u64,
    loaded_log_tail: Option<LoadedLogTail>,
    log_reset_owed: Option<LogResetOwed>,
    /// [`ContextRevision::graph`]'s live value: applied graph write
    /// ops, bumped in `logged_write` by the count that actually landed.
    /// Deliberately NOT `wal_seq` — that field freezes with the WAL
    /// disabled and rolls back on partial-batch log bookkeeping while
    /// the applied ops stand. Seeded from the sidecar at scan, floored
    /// with the replay top on load so a lagging sidecar catches up.
    graph_revision: u64,
    /// The `graph_revision` the image currently on disk reflects:
    /// seeded with `graph_revision` at construction (every entry is
    /// built from a sidecar beside its image, or create's zeros), and
    /// re-set by every path that publishes or loads an image —
    /// `flush_entry` (to its staging-time capture), the eviction save,
    /// compaction, and `ensure_hot`. (A replica's tailed refresh needs
    /// no entry here: it leaves the slot Cold, so the next load sets
    /// it, and a replica never writes a sidecar meanwhile.) Read
    /// only by [`Entry::sidecar_revision`] with the WAL off, where it
    /// is the sole honest `graph` value for a sidecar written between
    /// image publishes; with the WAL on the live value is persisted
    /// instead and this field is bookkeeping only.
    published_graph_revision: u64,
    /// Set when a compaction published its image, its directory fsync
    /// failed, and one synchronous retry failed too: memory runs on the
    /// compacted image while a power loss could still drop the rename
    /// and boot the old one. Until a publish lands durably — the next
    /// successful flush or eviction save clears it — `logged_write`
    /// refuses writes: one validated against the compacted graph could
    /// replay against the old image to a different result.
    publish_unsynced: bool,
    /// [`ContextRevision::config`]'s live value: metadata updates and
    /// embedding-refresh publications. Under the entry lock like its
    /// siblings so `update_meta` can bump-and-persist atomically (and
    /// roll both back together when the sidecar write fails).
    config_revision: u64,
    /// This incarnation's process-unique nonce — the retrieval cache's
    /// answer to delete-and-recreate, which restarts the revision
    /// counters at zero and could otherwise collide a recreated
    /// `context`'s key with a cached entry of the old incarnation.
    /// Minted at construction ([`next_cache_identity`]) and re-minted
    /// by `replica_refresh`: a tailed refresh deliberately `max`es the
    /// revision counters (they must never walk backward), which pins
    /// them still across an upstream delete+recreate — the one path
    /// where content switches lineage under an unmoved revision, and
    /// exactly what a fresh nonce makes unreachable. Never persisted:
    /// the cache it guards dies with the process.
    cache_identity: u64,
    /// Size of this `context`'s log on disk — the growth signal behind
    /// the `taguru_wal_bytes` gauge and the `TAGURU_WAL_MAX_BYTES`
    /// backstop. Advanced on append, re-stat'ed on load, zeroed on
    /// truncation; a log only shrinks after a successful image save,
    /// so sustained growth here means flushes are failing.
    wal_bytes: u64,
    /// Size of this `context`'s passage log on disk while cold — the same
    /// role as `wal_bytes` but for `PassageStore`, which only knows its
    /// own pending bytes while resident. Seeded at scan, refreshed the
    /// moment `evict_entry` drops the store back to cold; `gauge_snapshot`
    /// reads the live store when hot and this field otherwise, so it
    /// never has to re-stat the log on every scrape.
    passages_wal_bytes: u64,
    /// What this entry currently contributes to the global resident
    /// estimate (graph footprint; 0 while cold, deleted, or pinned —
    /// the budget covers unpinned residents only). Kept absolute and
    /// recounted under this lock, so the global sum cannot drift from
    /// double-applied deltas.
    counted_bytes: usize,
    /// The last failed image load, while it is being remembered: when
    /// it failed and the refusal it produced. While fresh
    /// ([`LOAD_FAILURE_RETRY`]), `ensure_hot` answers the cached
    /// refusal without touching the disk — a permanently corrupt
    /// `context` must not cost a full read + parse per request under
    /// client retries. Cleared by the next successful load; never
    /// persisted.
    load_failure: Option<(std::time::Instant, String)>,
    /// Bumped whenever `slot` is replaced by a NEW `Context` object
    /// while staying `Hot` — currently only `compact_context`. Plain
    /// u64 like `wal_seq`: every touch happens under this entry's write
    /// lock. `flush_entry` stages its bytes with the entry unlocked and
    /// re-checks `slot` on republish; that recheck sees Hot in both an
    /// untouched entry and a freshly-compacted one, so it cannot alone
    /// tell "unchanged since I read it" apart from "replaced by a
    /// compaction while I staged" — this generation is what makes the
    /// two distinguishable.
    image_generation: u64,
    /// [`MetaFile::schema_digest`]'s live value — seeded from the
    /// sidecar at scan/register, like `graph_revision`/`config_revision`
    /// above, and re-persisted by every `write_meta` call this entry
    /// makes so a flush can never let it quietly revert to `None`.
    /// `PUT /contexts/{id}/schema` (#380) is the one path that writes
    /// a NEW value here; this field exists so a value a hand-edited
    /// sidecar or a `PUT` recorded survives every flush cycle intact,
    /// the same durability story `config_revision` already has.
    schema_digest: Option<String>,
    /// The resident, validated schema this digest describes — `None`
    /// either for a schema-free `context` (`schema_digest` is also `None`)
    /// or for one whose schema is recorded but not yet resolved locally
    /// (a family mid-hydration on a replica, or a rename's freshly
    /// registered entry): [`AppState::schema_of`] tells the two apart
    /// and lazily resolves the second case. Populated at boot/cold-load
    /// by [`crate::schema::load_schema`] (§5.2's consistency check,
    /// already run there) and by `PUT /schema` itself on install — never
    /// re-derived speculatively, so a `GET` never re-reads the file this
    /// field's own digest already vouches for.
    schema: Option<Arc<crate::schema::InstalledSchema>>,
}

impl EntryInner {
    /// Mints a fresh [`cache_identity`](Self::cache_identity) — the
    /// one step every "content switched lineage under an unmoved
    /// revision" path (a replica's tailed refresh, a compaction that
    /// rebuilds the resident image) must take, so a retrieval-cache
    /// key minted against the old bytes becomes unreachable instead of
    /// colliding with the new ones.
    fn invalidate_cache_identity(&mut self) {
        self.cache_identity = next_cache_identity();
    }
}

/// Mints [`EntryInner::cache_identity`] values. A process-global
/// static rather than a field on `AppState` because entries are also
/// constructed before any state exists (the boot scan) — and the nonce
/// only has to be unique within this process, the retrieval cache's
/// whole lifetime.
fn next_cache_identity() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug)]
pub enum CreateError {
    /// The name is not usable as a `context` — currently only the empty
    /// string. The stem is the id now, so an empty name no longer
    /// endangers the files; it is refused because a blank display name
    /// renders every listing row and log line unreadable.
    InvalidName,
    Io(io::Error),
}

/// Why [`AppState::delete`] could not fully complete. `Io`: the entry is
/// gone from the registry, but there are files the
/// unlink loop could not remove (the durable marker keeps the next
/// boot on the job). `Unrecorded` reports that nothing was deleted.
#[derive(Debug)]
pub enum DeleteError {
    Io(io::Error),
    Unrecorded(io::Error),
}

#[derive(Debug)]
pub enum CreateGroupError {
    /// The requested id is already a `group` whose record differs from
    /// the one asked for (#995 decision 1). The same record asked for
    /// again is not this: a create retried under its id answers the
    /// standing row, which is how a broadcast that stopped partway
    /// converges.
    IdTaken,
    /// Same trap as [`CreateError::InvalidName`]: an empty name would
    /// persist as a bare `.group` file the boot scan (keying on the
    /// extension) never rediscovers.
    InvalidName,
    /// A listed member is not a registered `context` — carried by id so
    /// the client hears WHICH one. Strict on purpose: an add must never
    /// mint a dangling reference.
    NoSuchContext(String),
    /// A listed child id is not a registered `group` — the same
    /// strictness, one namespace over. A create can never trip the cycle
    /// check through this gate: a child naming the `group` being created
    /// is not registered yet, so it refuses here first.
    NoSuchGroup(String),
    /// The children exist but the shape is not allowed: a cycle, or a
    /// chain of more than [`groups::MAX_GROUP_DEPTH`] `groups`.
    Nesting(groups::NestingViolation),
    /// One of the two membership sets would hold more than
    /// [`groups::MAX_GROUP_MEMBERS`] ids; carries which one
    /// ("member `contexts`" / "child `groups`"). Judged before existence,
    /// like the request-list caps: a count needs no lookups.
    OverCap(&'static str),
    Io(io::Error),
}

#[derive(Debug)]
pub enum UpdateGroupError {
    NotFound,
    /// Same strictness as [`CreateGroupError::NoSuchContext`], for
    /// `add_context_ids`. Removals are exempt — removing an id that is
    /// not a member is an idempotent no-op, never an error.
    NoSuchContext(String),
    /// [`CreateGroupError::NoSuchGroup`]'s twin, for `add_group_ids`.
    NoSuchGroup(String),
    /// [`CreateGroupError::Nesting`]'s twin — and here the cycle arm is
    /// reachable: the `group` being updated IS registered, so adding it
    /// (or an ancestor) as its own child passes the existence gate and
    /// lands in the validator's lap.
    Nesting(groups::NestingViolation),
    /// [`CreateGroupError::OverCap`]'s twin, judged on the RESULT of
    /// the delta: removals apply first, so trading members out makes
    /// room in the same request. Checked before existence — the count
    /// needs no lookups, and a delta that cannot fit should not spend
    /// them.
    OverCap(&'static str),
    Io(io::Error),
}

#[derive(Debug)]
pub enum RenameContextError {
    NotFound,
    /// Same posture as [`CreateError::InvalidName`]: a blank display
    /// name would render every listing row and log line unreadable.
    InvalidName,
    Io(io::Error),
}

/// Why a `PUT /contexts/{id}/schema` (#380) did not persist.
#[derive(Debug)]
pub enum PutSchemaError {
    /// An already-persisted `label_alias` resolves to
    /// [`schema::SCHEMA_TYPE_LABEL`] — ADR 0009 §6.3 guard 3's
    /// migration-boundary counterpart. Carries the offending alias so
    /// the caller can name it and instruct a rename, mirroring
    /// `EMPTY_SOURCE`'s own collision wording in [`crate::export::render`]'s
    /// reserved-source-id refusals.
    ReservedAlias(String),
    /// Loading the `context` to inspect its live label-alias table
    /// failed — mirrors `update_meta`'s own `ensure_hot` failure arm.
    Load(String),
    /// A sidecar or schema-file write failed. The in-memory state has
    /// already been rolled back (best-effort for the schema file's own
    /// write — see [`AppState::put_schema`]'s doc), except when the new
    /// schema file could neither be replaced by the previous one nor
    /// synced: the schema is then installed, and a warning says so.
    Io(io::Error),
}

#[derive(Debug)]
pub enum RenameGroupError {
    NotFound,
    /// Same trap as [`CreateGroupError::InvalidName`], for the
    /// destination name.
    InvalidName,
    Io(io::Error),
}

/// Why [`AppState::restore_groups`] refused. Every arm but `Io` is a
/// validation refusal with NOTHING applied — the set is judged whole
/// before the first write. `Io` names how many records persisted
/// first; either way re-importing the same stream is exact, because a
/// restore is a replace and a replay converges.
#[derive(Debug)]
pub enum RestoreGroupsError {
    /// [`CreateGroupError::InvalidName`]'s twin — the parse layers
    /// refuse it first, but the invariant is the registry's.
    InvalidName,
    /// The same record id twice in one set: the set claims two
    /// truths for one `group`, and "last wins" would silently discard
    /// the other. The stream and file layers refuse duplicates with
    /// their line and path; this is the registry's own backstop.
    Duplicate(String),
    /// A member of the `group` (by id) is not a registered `context`. As
    /// strict as [`CreateGroupError::NoSuchContext`] — batches of the
    /// same run applied first, so "import `contexts` and `groups`
    /// together" satisfies it, and anything else deserves the refusal.
    NoSuchContext { group: String, context: String },
    /// A child id of the `group` is neither registered nor in the
    /// restore set itself (records in one set may reference each other
    /// in any order — children land before the parents that add them).
    NoSuchChild { group: String, child: String },
    /// [`CreateGroupError::OverCap`]'s twin, judged per record.
    OverCap { group: String, field: &'static str },
    /// The set's records plus the standing `groups` would close a cycle
    /// or stack more than [`groups::MAX_GROUP_DEPTH`] `groups`.
    Nesting(groups::NestingViolation),
    /// A record would not persist; the `applied` records before it did,
    /// and `trimmed` more stand with only the children the restore
    /// removes taken out (their whole rows had yet to land — see
    /// [`AppState::restore_groups`]). Every such partial state is a
    /// valid table: nothing dangles, nests too deep or loops (#1170).
    /// The counts include `group` itself when its rename landed and
    /// only the directory fsync after it failed
    /// ([`crate::storage::is_published_unsynced`]): its file is there,
    /// the next boot registers it, and memory already holds it.
    Io {
        group: String,
        applied: usize,
        trimmed: usize,
        error: io::Error,
    },
    /// The request budget ran out mid-write; the `applied` and
    /// `trimmed` records before it landed durably, as for [`Self::Io`].
    /// Re-importing the stream is exact — a restore is a replace and a
    /// replay converges.
    Timeout { applied: usize, trimmed: usize },
}

impl RestoreGroupsError {
    /// The id of the `group` the refusal is about, when it is about one
    /// (#863): every validation arm and the persistence arm name theirs;
    /// an empty name and the budget running out name none.
    pub fn group(&self) -> Option<&str> {
        match self {
            Self::Duplicate(group)
            | Self::NoSuchContext { group, .. }
            | Self::NoSuchChild { group, .. }
            | Self::OverCap { group, .. }
            | Self::Nesting(groups::NestingViolation::Cycle(group))
            | Self::Nesting(groups::NestingViolation::TooDeep(group))
            | Self::Io { group, .. } => Some(group),
            Self::InvalidName | Self::Timeout { .. } => None,
        }
    }

    /// How many records landed as restored despite the refusal — zero
    /// for every validation arm, the count for [`Self::Io`] (the failing
    /// record included when it was published before its fsync failed)
    /// and [`Self::Timeout`].
    pub fn applied(&self) -> usize {
        match self {
            Self::Io { applied, .. } | Self::Timeout { applied, .. } => *applied,
            _ => 0,
        }
    }

    /// How many records stand trimmed — only the children the restore
    /// removes taken out — because the refusal stopped the call before
    /// their whole rows landed. Zero for every validation arm.
    pub fn trimmed(&self) -> usize {
        match self {
            Self::Io { trimmed, .. } | Self::Timeout { trimmed, .. } => *trimmed,
            _ => 0,
        }
    }

    /// One sentence for both entrances, [`crate::ingest::ApplyRefusal::text`]'s
    /// twin: the CLI prints it, the HTTP endpoint sends the same words
    /// under the matching status.
    pub fn text(&self) -> String {
        match self {
            Self::InvalidName => "a group name must not be empty".to_string(),
            Self::Duplicate(group) => {
                format!("group '{group}' appears twice in the restore set")
            }
            Self::NoSuchContext { group, context } => format!(
                "group '{group}' names member context '{context}', which does not exist; \
                 no group was applied (sources of the same stream apply first — import \
                 the contexts, then the groups)"
            ),
            Self::NoSuchChild { group, child } => format!(
                "group '{group}' names child group '{child}', which neither exists nor \
                 rides this stream; no group was applied"
            ),
            Self::OverCap { group, field } => format!(
                "group '{group}' would bundle more than {} {field}; no group was applied \
                 — split into nested child groups",
                groups::MAX_GROUP_MEMBERS
            ),
            Self::Nesting(groups::NestingViolation::Cycle(group)) => format!(
                "the restored nesting would close a cycle through group '{group}'; \
                 no group was applied"
            ),
            Self::Nesting(groups::NestingViolation::TooDeep(group)) => format!(
                "the restored nesting would stack more than {} groups under group \
                 '{group}'; no group was applied",
                groups::MAX_GROUP_DEPTH
            ),
            Self::Io {
                group,
                applied,
                trimmed,
                error,
            } => format!(
                "group '{group}' could not be persisted after {}: {error} — re-importing \
                 the stream is exact",
                landed_summary(*applied, *trimmed)
            ),
            Self::Timeout { applied, trimmed } => format!(
                "the request budget ran out after {}; re-importing the stream is exact",
                landed_summary(*applied, *trimmed)
            ),
        }
    }
}

/// "N group record(s) landed", plus the trimmed ones when there are
/// any — the shared tail of [`RestoreGroupsError::text`]'s `Io` and
/// `Timeout` sentences.
fn landed_summary(applied: usize, trimmed: usize) -> String {
    if trimmed == 0 {
        format!("{applied} group record(s) landed")
    } else {
        format!(
            "{applied} group record(s) landed and {trimmed} more had only the child \
             groups the restore removes taken out"
        )
    }
}

/// One `group` as a row serves it: its id, its display name, and its
/// membership.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupView {
    pub id: String,
    pub name: String,
    pub record: GroupRecord,
}

/// What restoring one `group` record amounted to, for the import report:
/// the record now stands either way, and the label says what it
/// replaced.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GroupRestoreOutcome {
    Created,
    Replaced,
    /// The standing record already equalled the incoming one — nothing
    /// was rewritten, which is what makes re-importing a stream a
    /// cheap no-op instead of a directory-wide fsync storm.
    Unchanged,
}

impl GroupRestoreOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Replaced => "replaced",
            Self::Unchanged => "unchanged",
        }
    }
}

/// What one compaction accomplished — the before/after footprint and
/// the dead weight shed, for the CLI report and the endpoint response.
/// `Deserialize` lets `compact --url` read this straight back out of a
/// `POST /contexts/{id}/compact` response, so the remote path can
/// render the exact same report line the local path does.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CompactOutcome {
    pub bytes_before: usize,
    pub bytes_after: usize,
    pub dead_edges: usize,
    pub aliases_dropped: usize,
    /// Whether the passage log was rewritten too (#437) — dropping
    /// retracted sources' text bytes, which otherwise linger behind
    /// tombstones until the log's own size-triggered compaction.
    /// `false` when the `context` has no passage history to rewrite or
    /// the rewrite failed (warned, never fatal — the graph compaction
    /// above it already succeeded). `#[serde(default)]` so `compact
    /// --url` still reads an older server's response.
    #[serde(default)]
    pub passages_compacted: bool,
    /// Whether the rebuilt image this response describes was durably
    /// published (#586). `bytes_after` is computed from the in-memory
    /// rebuild alone, so the call is not a failure when the publish
    /// falls short, but the response must not silently claim the
    /// smaller footprint is durable when it is not. `false` has two
    /// shapes: the image never landed (a full disk, most plausibly, on
    /// the very endpoint whose job is reclaiming space) — the `context`
    /// keeps its previous image and the numbers describe the rebuild
    /// that was not applied; compact again — or it landed but its
    /// directory fsync failed even after one retry — the `context` runs
    /// on the compacted image and refuses writes until the next flush
    /// re-publishes it durably (`EntryInner::publish_unsynced`).
    /// `#[serde(default = "default_image_persisted")]` reads an older
    /// server's response (which never lied about this — it simply
    /// never said) as the historically true case, not a false alarm.
    #[serde(default = "default_image_persisted")]
    pub image_persisted: bool,
}

/// [`CompactOutcome::image_persisted`]'s `serde(default)` — `true`,
/// not `false`: a server predating this field never reported a
/// publish failure separately from the call's own error return, so
/// silence is the pre-#586 evidence of success, and defaulting to
/// `false` would flag every old response as suspect for no reason.
fn default_image_persisted() -> bool {
    true
}

/// One `context`'s [`CompactOutcome`] inside a
/// [`AppState::run_maintenance_compaction`] sweep, named so the sweep's
/// response can say which `contexts` it touched.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceCompactionEntry {
    pub name: String,
    #[serde(flatten)]
    pub outcome: CompactOutcome,
}

/// One candidate [`AppState::run_maintenance_compaction`] selected but
/// could not compact at all — [`AccessError`] other than
/// [`AccessError::DeadlineExceeded`], which ends the sweep instead of
/// producing a skip. Named so the sweep's response can say WHICH
/// `contexts` it gave up on and why, rather than only how many landed:
/// before #586 a sweep that failed on every single candidate still
/// answered `200 {"contexts": [], "deadline_exceeded": false}`,
/// indistinguishable from a fleet with nothing left to compact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceCompactionSkip {
    pub name: String,
    pub error: String,
}

/// What a `POST /maintenance/compact` sweep accomplished: every `context`
/// it compacted, worst dead ratio first, and whether the deadline cut
/// the sweep short of the full candidate list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceCompactionOutcome {
    pub contexts: Vec<MaintenanceCompactionEntry>,
    pub deadline_exceeded: bool,
    /// Candidates the sweep selected but could not compact — a load
    /// failure, a quota refusal, anything short of the deadline
    /// cutting the sweep short. `#[serde(default)]` so `compact --url`
    /// still reads an older server's response, which never reported
    /// this at all (see [`MaintenanceCompactionSkip`]'s doc).
    #[serde(default)]
    pub skipped: Vec<MaintenanceCompactionSkip>,
}

/// Why an operation on a named `context` could not run.
#[derive(Debug)]
pub enum AccessError {
    NotFound,
    /// The `context` exists but its image could not be loaded from disk.
    Load(String),
    /// The write-ahead log could not durably record the operation;
    /// NOTHING was applied — the client must never hold a 200 the
    /// disk cannot replay.
    Unpersisted(String),
    /// The request's time budget ran out partway through a
    /// `block_in_place` section. Never produced by the CLI binaries —
    /// they pass `Deadline::unbounded()` — only by HTTP handlers.
    DeadlineExceeded,
    /// The `context` is at or over its declared storage ceiling
    /// (`TAGURU_CONTEXT_QUOTAS`), so a growth write was refused —
    /// 507 `storage_full`, the same client contract as the library's
    /// own capacity cap. Deliberately distinct from [`Self::Unpersisted`]:
    /// that 500 means the SERVER is failing to persist (an operator
    /// problem); this means the `context`'s allotment is spent (retract,
    /// compact, or raise the quota).
    QuotaExceeded(String),
}

/// The one refusal message every storage-quota gate serves (the write
/// path's two gates and an import batch's admission), naming the ways
/// down so a refused client is never stranded at the ceiling. The quota
/// entry is keyed by `id` (#966), so the message carries it beside the
/// display `name`.
pub(crate) fn storage_quota_message(name: &str, id: &str, used: u64, ceiling: u64) -> String {
    format!(
        "context '{name}' ({id}) is at its storage quota ({used} of {ceiling} bytes): \
         retract or compact to shrink it, or raise its TAGURU_CONTEXT_QUOTAS entry"
    )
}

/// One requested association — the wire shape of the associations
/// endpoint and the WAL payload, one struct for both so they cannot
/// drift apart.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct AssocOp {
    pub subject: String,
    pub label: String,
    pub object: String,
    pub weight: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Locates the fact within `source` (e.g. a paragraph index).
    /// Meaningless without a source, so it is only ever honored when
    /// `source` is also present — see [`apply_op`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paragraph: Option<u32>,
}

/// A batch write that got partway before the library rejected an
/// item: how many ops applied, the rejection's message (the exact
/// text each op family always reported), and whether it was a
/// capacity error (507) rather than a conflict (409).
#[derive(Debug)]
pub struct PartialWrite {
    pub applied: usize,
    pub message: String,
    pub full: bool,
}

/// Default per-`context` WAL ceiling (`TAGURU_WAL_MAX_BYTES`): a healthy
/// server truncates the log every flush interval, so a log this large
/// means the image has been failing to save for a long time — refuse
/// new writes rather than grow without bound.
pub const DEFAULT_WAL_MAX_BYTES: usize = 256 * 1024 * 1024;

/// Default ceiling for a `context`'s PASSAGE log
/// (`TAGURU_PASSAGES_WAL_MAX_BYTES`). Larger than the graph's: the
/// ratio-triggered compaction legitimately lets the log grow to about
/// the snapshot's own size before compacting, so this is sized as a
/// backstop for a compaction that is failing outright, not as a bound
/// any healthy `context` ever nears (the refusal additionally requires
/// the log to have outgrown 2× the last snapshot — see
/// `PassageStore::store`).
pub const DEFAULT_PASSAGES_WAL_MAX_BYTES: usize = 1024 * 1024 * 1024;

/// Default trigger for ratio-triggered auto-compaction (issue #135):
/// compact once a `context`'s dead ratio strictly exceeds this — dead
/// weight outgrowing live content, the graph-side restatement of the
/// passages store's own `COMPACT_RATIO = 1` (pending log outgrows the
/// snapshot). Edges, not bytes, because the graph's dead weight has an
/// exact edge measure ([`Context::dead_ratio`]) while its byte measure
/// is a lower bound only (arena slack), and the maintenance API
/// already drew the operational line on the same scale.
pub const DEFAULT_AUTO_COMPACT_RATIO: f64 = 0.5;

/// Default resident cache budget (`TAGURU_CACHE_BYTES`) — the ceiling
/// [`AppState::enforce_budget`] evicts unpinned `contexts` down to.
/// Sized so an ordinary single-node deploy never touches the eviction
/// path at all: the sweep's cost (an O(`contexts`) snapshot plus five
/// lock acquisitions per candidate) is only paid by a fleet that
/// genuinely outgrows it, while 512 MiB still fits comfortably beside
/// the process's other allocations on the smallest container shape
/// the README's rollout note assumes. Pinned `contexts` live OUTSIDE
/// this budget (they are never eviction candidates), so a deployment
/// that pins everything is not bounded by it and should size the host
/// by the sum of its pinned footprints instead.
pub const DEFAULT_CACHE_BYTES: usize = 512 * 1024 * 1024;

/// One `context`'s declared ceilings (issue #136), parsed from the
/// `TAGURU_CONTEXT_QUOTAS` JSON env. Both fields optional — a
/// declaration may cap disk, cache share, or both — but never neither
/// (the parser refuses an empty quota). `deny_unknown_fields` because a
/// typo'd field name must fail loudly, not silently mean "unlimited".
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextQuota {
    /// On-disk ceiling across the `context`'s whole file family — the
    /// same sum `taguru_context_disk_bytes` serves. At or over it,
    /// growth writes are refused with 507 `storage_full`; shrink paths
    /// (retract, unalias, compact, delete) stay open — they are how a
    /// `context` gets back under.
    #[serde(default)]
    pub storage_bytes: Option<u64>,
    /// Maximum resident share within the global `TAGURU_CACHE_BYTES`:
    /// not a reservation — slack stays usable by anyone — but under
    /// pressure a `context` past this is evicted before any compliant
    /// one, so the eviction damage one saturating `context` can inflict
    /// on the rest is bounded by its ceiling. Pinning wins over this:
    /// a pinned `context` never enters the sweep at all.
    #[serde(default)]
    pub cache_bytes: Option<u64>,
}

/// Parses `TAGURU_CONTEXT_QUOTAS` — one JSON object mapping `context` id
/// names to [`ContextQuota`]s, the same declarative-policy shape as
/// `TAGURU_KEY_GRANTS`. And the same failure posture: a deployment that
/// DECLARED quotas must not run without them, so any parse or
/// validation error refuses boot (the caller exits) instead of the
/// env module's usual warn-and-default. Keys are context IDs (#966):
/// a key that is not one — a display name, say — would match no
/// `context` ever and so silently leave it uncapped, which a declared
/// ceiling must never do, so it refuses boot too. Naming an id that
/// does not exist yet is fine — `contexts` are created at runtime
/// (an import header may even choose the id), and the declaration
/// simply waits for it.
pub fn parse_context_quotas(json: Option<&str>) -> Result<HashMap<String, ContextQuota>, String> {
    let Some(json) = json else {
        return Ok(HashMap::new());
    };
    if json.trim().is_empty() {
        return Err("TAGURU_CONTEXT_QUOTAS is set but empty".to_string());
    }
    let quotas: HashMap<String, ContextQuota> = serde_json::from_str(json).map_err(|error| {
        format!(
            "TAGURU_CONTEXT_QUOTAS is not the documented JSON shape \
             ({{\"<context id>\": {{\"storage_bytes\": …, \"cache_bytes\": …}}}}): {error}"
        )
    })?;
    for (name, quota) in &quotas {
        if !is_context_id(name) {
            return Err(format!(
                "TAGURU_CONTEXT_QUOTAS key '{name}' is not a context id: keys are \
                 lowercase hyphenated UUIDs — the id column of GET /contexts — not \
                 display names"
            ));
        }
        if quota.storage_bytes.is_none() && quota.cache_bytes.is_none() {
            return Err(format!(
                "TAGURU_CONTEXT_QUOTAS declares no ceiling for '{name}' — \
                 give it storage_bytes, cache_bytes, or drop the entry"
            ));
        }
        if quota.storage_bytes == Some(0) || quota.cache_bytes == Some(0) {
            return Err(format!(
                "TAGURU_CONTEXT_QUOTAS gives '{name}' a zero ceiling, which would refuse \
                 every write (storage) or every residency (cache) — grant keys \
                 read-only via TAGURU_KEY_GRANTS if that is the intent"
            ));
        }
    }
    Ok(quotas)
}

/// The boot knobs `taguru serve` and `taguru import` read identically —
/// one reading, so the two entrances cannot drift. The values stay
/// visible (rather than being swallowed by [`AppState::boot_with`])
/// because serve's "server ready" line reports them.
pub struct BootConfig {
    pub data_dir: PathBuf,
    pub cache_bytes: usize,
    pub wal_enabled: bool,
    /// Whether import batches bracket their mutations with the durable
    /// batch-open marker. Always true from [`BootConfig::from_env`]
    /// (no environment variable — this is a property of the host's
    /// recovery story, not a deployment knob): only an idempotent
    /// offline importer whose sync point advances on success alone
    /// (taguru-code, issue #443 item 2) may opt out, because there
    /// "re-run the sync" already repairs any tear the marker would
    /// have detected — and the marker's `write_atomic` is 2 of the
    /// ~3 fsyncs each imported file costs.
    pub import_markers_enabled: bool,
    pub wal_max_bytes: usize,
    pub passages_wal_max_bytes: usize,
    pub embed_passages: bool,
    pub passage_vector_limit: usize,
    pub embed_parallel: usize,
    pub semantic_floor: Option<f32>,
    pub per_context_metrics: PerContextMetrics,
    pub auto_compact: Option<f64>,
    /// Per-`context` ceilings (issue #136). Empty from
    /// [`BootConfig::from_env`]: the declaration is policy for the
    /// HTTP surface, so only `serve` parses `TAGURU_CONTEXT_QUOTAS`
    /// (refusing boot on a broken one) and assigns it here — the
    /// offline commands run as the operator, outside the policy.
    pub context_quotas: HashMap<String, ContextQuota>,
}

/// Default ceiling on how many rows per `context` get a vector
/// (`TAGURU_PASSAGE_VECTOR_LIMIT`; a row is a paragraph text or one of
/// its doc2query questions). The vector lane's footprint is
/// rows × dimensions × 4 bytes — 20 000 rows of a 1536-dim model
/// is ~120 MiB — and past the limit the lexical lane still serves
/// every paragraph; only the semantic lane goes partial.
pub const DEFAULT_PASSAGE_VECTOR_LIMIT: usize = 20_000;

// The ANN path must stay reachable in default configuration: a store
// capped below the activation threshold would make the whole
// [`crate::embedding::PassageAnnIndex`] dead code, as it silently was
// when the threshold sat at 50k over a 20k default limit. Bumping
// either constant past the other is a decision, not an accident — make
// it fail the build.
const _: () = assert!(crate::embedding::PASSAGE_ANN_THRESHOLD <= DEFAULT_PASSAGE_VECTOR_LIMIT);

/// One fused passage-search hit with its per-lane evidence: 1-based
/// rank and raw score in each lane that surfaced it. BM25 scores and
/// cosine similarities live on different scales — which is exactly why
/// the fusion above them is rank-based.
#[derive(Debug)]
pub struct PassageSearchHit {
    pub source: String,
    pub index: u32,
    pub score: f32,
    pub text: String,
    pub bm25: Option<(usize, f32)>,
    pub vector: Option<(usize, f32)>,
    /// The record `text` was cut from — the same snapshot, so a caller
    /// reading the source's metadata here (a communities artifact reads
    /// its summary's fingerprint tag) can never pair one write's text
    /// with another write's metadata. A moved `Arc`, never a copy.
    pub(crate) record: std::sync::Arc<crate::passages::PassageRecord>,
    pub(crate) annotations: Vec<crate::passages::AnnotationView>,
}

/// One passage search's whole account: the served hits plus what each
/// lane did for this call — the response-level half of the evidence
/// posture ([`PassageSearchHit`] carries the per-hit half). The handler
/// serializes `lanes` into the response's `plan`, so a caller can tell
/// "the semantic lane found nothing" from "the semantic lane never ran"
/// without a separate explain call. `filter` is the source filter's
/// account (#167), present exactly when the call carried one.
#[derive(Debug)]
pub struct PassageSearch {
    pub hits: Vec<PassageSearchHit>,
    pub lanes: PassageSearchLanes,
    pub filter: Option<SourceFilterReport>,
}

/// What one search's source filter (#167) selected: how many sources
/// were eligible to answer, out of how many the `context` stores — the
/// numbers the response plan reports so an empty page under a narrow
/// filter is diagnosable without a second call.
#[derive(Debug, Clone, Copy)]
pub struct SourceFilterReport {
    pub eligible: usize,
    pub total: usize,
}

/// What the two lanes did for one search call, including the two early
/// returns that answer before either lane starts — an empty result must
/// still say WHY it is empty.
#[derive(Debug)]
pub(crate) enum PassageSearchLanes {
    /// The query yields no searchable terms; the search answered the
    /// empty list before either lane ran.
    NoQueryTerms,
    /// `limit` was 0; nothing could be served, so neither lane ran.
    ZeroLimit,
    /// The lexical lane ran; `vector` is the semantic lane's account.
    Ran { vector: VectorLaneStatus },
}

impl PassageSearchLanes {
    /// The lane states that recover with no revision bump (the
    /// provider or the disk comes back; no key moves) — the handlers' fill gate:
    /// a transiently degraded result must not be pinned into the
    /// retrieval caches, where it would keep serving BM25-only answers
    /// (and canonicalize paraphrases onto them) until an unrelated
    /// write. `ModelChanged` stays OUT of this exclusion
    /// (cacheable) on the premise that a vector publish or a config
    /// change DOES move the key — `refresh_passage_embeddings`
    /// (`registry/embeddings.rs`) calls `bump_config_revision` exactly
    /// when `published_change` is true, i.e. whenever it actually
    /// changes what is served, which is the only case that could
    /// disagree with a fill cached under the OLD key. That call is
    /// pinned by
    /// `a_passage_vector_publish_moves_the_search_passages_key`
    /// (`registry/retrieval_cache.rs`) — if it is ever removed, that
    /// test fails, not silently. #602 item 2: the risk this doc used
    /// to leave unaddressed is a refresh that keeps FAILING rather
    /// than never running — the key then never moves and a
    /// `ModelChanged` fill stays pinned indefinitely.
    /// That is a correct (if stale-until-fixed) answer, not a
    /// correctness bug, and it is observable: `timed_embed_for_refresh`
    /// records every attempt in `taguru_embedding_requests_total{
    /// operation="refresh",outcome="failed"}`, so an operator
    /// diagnosing a persistently lexical-only result set has a signal
    /// to look at.
    pub(crate) fn transiently_degraded(&self) -> bool {
        matches!(
            self,
            Self::Ran {
                vector: VectorLaneStatus::QueryEmbeddingFailed(_)
                    | VectorLaneStatus::Unreadable
                    | VectorLaneStatus::WidthChanged { .. }
            }
        )
    }

    /// The `taguru.search.lanes` span attribute's source of truth (ADR
    /// 0008 §6) — an exhaustive `match`, so a new variant here fails
    /// the build instead of silently exporting nothing.
    pub(crate) fn code(&self) -> &'static str {
        match self {
            PassageSearchLanes::NoQueryTerms => "no_query_terms",
            PassageSearchLanes::ZeroLimit => "zero_limit",
            PassageSearchLanes::Ran { .. } => "ran",
        }
    }
}

/// The semantic lane's response-level account: [`VectorLaneReport`]'s
/// taxonomy minus the explain-only per-target cosine. Two types on
/// purpose — explain scores one named target and needs the cosine;
/// search reports the lane as a whole and must not pretend to have
/// one. The api layer maps both through one set of wire reason
/// strings, so the taxonomies cannot drift apart in prose.
#[derive(Debug)]
pub(crate) enum VectorLaneStatus {
    /// `TAGURU_EMBED_PASSAGES` is off, or no provider is configured —
    /// `provider_configured` says which.
    Off { provider_configured: bool },
    /// The lane should have run; the provider refused the query.
    QueryEmbeddingFailed(String),
    /// Nothing embedded yet (no sidecar rows).
    NoVectors,
    /// The sidecar could not be loaded, so what it holds is unknown.
    Unreadable,
    /// The sidecar's rows belong to another model; they are never
    /// served, and the next refresh discards and re-embeds them.
    ModelChanged { stored: String, current: String },
    /// The sidecar's rows have a different dimension than the provider
    /// now answers (a dimensions setting changed behind a stable model
    /// name, #133). Scored anyway they would all be `similarity`'s
    /// silent 0.0 — so they are never served, and the next refresh
    /// discards and re-embeds them, exactly like a model change.
    WidthChanged { stored: usize, current: usize },
    /// The sweep ran, dropping matches below `floor` — the effective
    /// value after the override → `context` setting → server default
    /// chain, the one threshold a caller cannot reconstruct alone.
    Ran { floor: f32 },
}

impl VectorLaneStatus {
    /// The `taguru.search.vector.outcome` span attribute's source of
    /// truth (ADR 0008 §6) — an exhaustive `match`, so a new variant
    /// here fails the build instead of silently exporting nothing.
    pub(crate) fn code(&self) -> &'static str {
        match self {
            VectorLaneStatus::Off { .. } => "off",
            VectorLaneStatus::QueryEmbeddingFailed(_) => "query_embedding_failed",
            VectorLaneStatus::NoVectors => "no_vectors",
            VectorLaneStatus::Unreadable => "unreadable",
            VectorLaneStatus::ModelChanged { .. } => "model_changed",
            VectorLaneStatus::WidthChanged { .. } => "width_changed",
            VectorLaneStatus::Ran { .. } => "ran",
        }
    }
}

/// The outcome of resolving one `(source, paragraph index)` citation:
/// found, or which half of the lookup missed. Kept distinct from the
/// outer `Option<io::Result<_>>` (`context`-absent / I/O failure), which
/// stays reserved for the store itself being unreachable.
#[derive(Debug)]
pub(crate) enum CitationLookup {
    Found {
        text: String,
        section: Option<String>,
        locator: Option<crate::passages::Locator>,
        annotations: Vec<crate::passages::AnnotationView>,
    },
    UnknownSource,
    IndexOutOfRange,
}

/// The section label and typed citation locator (ADR 0007 §7) resolved
/// for one `(source, paragraph)` pair — [`AppState::resolve_markers`]'s
/// per-key result. Each half is independently `None` when that
/// paragraph carries no such marker; never a fabricated value.
#[derive(Debug, Clone, Default)]
pub(crate) struct Markers {
    pub(crate) section: Option<String>,
    pub(crate) locator: Option<crate::passages::Locator>,
}

/// Accumulator behind the fusion: each lane keeps the (rank, score,
/// paragraph hash) it actually scored, so staleness settles per lane
/// against the store's current text.
#[derive(Default)]
struct FusedHit {
    bm25: Option<(usize, f32, u64)>,
    vector: Option<(usize, f32, u64)>,
}

/// The outcome of locating a search-explain target, in
/// [`CitationLookup`]'s shape: the non-`Explained` arms end the
/// explanation before any scoring runs, and the outer
/// `Option<io::Result<_>>` stays reserved for `context`-absent /
/// store-unreachable.
#[cfg_attr(test, derive(Debug))]
pub(crate) enum PassageExplainLookup {
    /// The store holds no record for the source — never stored under
    /// this name, or stored and later retracted: the store keeps no
    /// tombstone history, so the two are indistinguishable by design.
    UnknownSource,
    IndexOutOfRange {
        paragraphs: usize,
    },
    /// The source exists and is validly addressed, but the request's
    /// source filter (#167) excludes it — the search being explained
    /// never considered it, so no lane evidence could apply.
    FilteredOut,
    /// The query yields no searchable terms; a search of it answers
    /// the empty list before either lane runs.
    NoQueryTerms,
    Explained(Box<PassageSearchExplanation>),
}

/// Everything `explain_passage_search` established, verdict-free — the
/// registry reports what happened; the API layer names the verdict and
/// writes the summary from it.
#[cfg_attr(test, derive(Debug))]
pub(crate) struct PassageSearchExplanation {
    /// The paragraph the explanation settled on.
    pub(crate) paragraph: u32,
    /// How many paragraphs the source holds.
    pub(crate) paragraphs: usize,
    /// Whether the request named the paragraph or the best showing was
    /// chosen for it.
    pub(crate) paragraph_named: bool,
    /// The query's terms — every deduplicated key with its spelling,
    /// in first-occurrence order, exactly the grams both lanes ran.
    pub(crate) query_terms: Vec<(String, u64)>,
    /// The lexical lane's per-term evidence for the target paragraph
    /// (query-term order). `None` when the index holds no live,
    /// current-text slot for it.
    pub(crate) lexical: Option<crate::bm25::IndexEvidence>,
    /// The target paragraph's own spellings (questions included,
    /// deduplicated) — materialized only when the paragraph shares no
    /// term with the query, the verdict that needs both sides shown.
    pub(crate) paragraph_terms: Option<Vec<String>>,
    /// The vector lane's account.
    pub(crate) vector: VectorLaneReport,
    /// Whether the ranking fused both lanes (RRF) or served raw BM25 —
    /// true iff the vector lane RAN (`vector` is `VectorLaneReport::
    /// Ran`), never "iff a candidate survived the floor": a lane that
    /// swept and found nothing above the floor still committed the
    /// whole ranking to the RRF scale (#601). `score`/`rank` below and
    /// `cutoff_score` are two different rerankings of the SAME lanes
    /// (unbounded vs. `limit`-pooled) and are therefore always on this
    /// one scale together.
    pub(crate) fused: bool,
    /// The full ranking's size: every candidate either lane surfaced,
    /// staleness-validated, nothing truncated.
    pub(crate) ranked: usize,
    /// The target's place in that full ranking (1-based), its score
    /// there, and its per-lane showings.
    pub(crate) rank: Option<usize>,
    pub(crate) score: Option<f32>,
    pub(crate) bm25_lane: Option<(usize, f32)>,
    pub(crate) vector_lane: Option<(usize, f32)>,
    /// The request's limit, whether the target is served at it, and
    /// the weakest score that was — the bar the target had to clear.
    pub(crate) limit: usize,
    pub(crate) served: bool,
    pub(crate) cutoff_score: Option<f32>,
    pub(crate) limit_to_reach: LimitToReach,
}

/// The probe for the smallest limit that would serve the explain
/// target has three different endings a bare `Option<usize>` cannot
/// tell apart (#601 item 4): verified reachable, never ranked at all,
/// or the probe exhausted its search space (the raw ceiling every
/// lane's row count bounds) without reaching it.
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) enum LimitToReach {
    /// The smallest limit VERIFIED to serve the target, by rerunning
    /// the real serve computation, pool caps included.
    At(usize),
    /// The target ranks nowhere in the full (unbounded) ranking —
    /// there is no limit that would serve it.
    NotRanked,
    /// The target ranks somewhere in the full ranking, but the probe
    /// never confirmed a limit that serves it — either every probed
    /// limit up to the raw ceiling missed (RRF against capped pools
    /// can seat a late double-lane candidate above a mid-pool
    /// single-lane hit, so a rank in the unbounded ranking does not by
    /// itself guarantee a reachable limit), or the request's deadline
    /// cut the probe short first. The two are not distinguished: a
    /// truncated probe cannot claim "tried the whole raw ceiling and
    /// failed" any more truthfully than it can claim success.
    Unreachable,
}

/// The vector lane's side of an explanation: why it did not run, or
/// what it saw when it did.
#[cfg_attr(test, derive(Debug))]
pub(crate) enum VectorLaneReport {
    /// `TAGURU_EMBED_PASSAGES` is off, or no provider is configured —
    /// `provider_configured` says which.
    Off { provider_configured: bool },
    /// The lane should have run; the provider refused the query.
    QueryEmbeddingFailed(String),
    /// Nothing embedded yet (no sidecar rows).
    NoVectors,
    /// The sidecar could not be loaded, so what it holds is unknown.
    Unreadable,
    /// The sidecar's rows belong to another model; they are never
    /// served, and the next refresh discards and re-embeds them.
    ModelChanged { stored: String, current: String },
    /// The sidecar's rows have a different dimension than the provider
    /// now answers — never served, re-embedded by the next refresh
    /// (see [`VectorLaneStatus::WidthChanged`]).
    WidthChanged { stored: usize, current: usize },
    /// The sweep ran under `floor`; `cosine` is the target's best
    /// current-text row (text or doc2query question), `None` when it
    /// has none — not yet embedded, or embedded before its last edit.
    Ran { floor: f32, cosine: Option<f32> },
}

/// The vector lane's status apart from actually running — everything
/// [`VectorLaneStatus`] and [`VectorLaneReport`] have in common (issue
/// #605), so their 5 non-`Ran` variants have exactly one declaration
/// between them instead of two hand-synced copies. Each enum's own
/// `From<VectorLaneIdle>` impl is a trivial 1:1 mapping — and, being an
/// exhaustive match, a variant added here without adding it to BOTH
/// impls fails the build instead of silently drifting. `search.rs`'s
/// `classify_vector_lane` is the one place that builds this from
/// `(cue, gate)`; `Ran` itself stays out because it's the one variant
/// whose payload differs (a cosine, for explain's one named target;
/// none, for search's whole lane) — each caller builds its own after
/// classification says it can.
pub(crate) enum VectorLaneIdle {
    /// `TAGURU_EMBED_PASSAGES` is off, or no provider is configured —
    /// `provider_configured` says which.
    Off { provider_configured: bool },
    /// The lane should have run; the provider refused the query.
    QueryEmbeddingFailed(String),
    /// Nothing embedded yet (no sidecar rows).
    NoVectors,
    /// The sidecar could not be loaded, so what it holds is unknown.
    Unreadable,
    /// The sidecar's rows belong to another model; they are never
    /// served, and the next refresh discards and re-embeds them.
    ModelChanged { stored: String, current: String },
    /// The sidecar's rows have a different dimension than the provider
    /// now answers (a dimensions setting changed behind a stable model
    /// name, #133) — never served, re-embedded by the next refresh.
    WidthChanged { stored: usize, current: usize },
}

impl From<VectorLaneIdle> for VectorLaneStatus {
    fn from(idle: VectorLaneIdle) -> Self {
        match idle {
            VectorLaneIdle::Off {
                provider_configured,
            } => Self::Off {
                provider_configured,
            },
            VectorLaneIdle::QueryEmbeddingFailed(error) => Self::QueryEmbeddingFailed(error),
            VectorLaneIdle::NoVectors => Self::NoVectors,
            VectorLaneIdle::Unreadable => Self::Unreadable,
            VectorLaneIdle::ModelChanged { stored, current } => {
                Self::ModelChanged { stored, current }
            }
            VectorLaneIdle::WidthChanged { stored, current } => {
                Self::WidthChanged { stored, current }
            }
        }
    }
}

impl From<VectorLaneIdle> for VectorLaneReport {
    fn from(idle: VectorLaneIdle) -> Self {
        match idle {
            VectorLaneIdle::Off {
                provider_configured,
            } => Self::Off {
                provider_configured,
            },
            VectorLaneIdle::QueryEmbeddingFailed(error) => Self::QueryEmbeddingFailed(error),
            VectorLaneIdle::NoVectors => Self::NoVectors,
            VectorLaneIdle::Unreadable => Self::Unreadable,
            VectorLaneIdle::ModelChanged { stored, current } => {
                Self::ModelChanged { stored, current }
            }
            VectorLaneIdle::WidthChanged { stored, current } => {
                Self::WidthChanged { stored, current }
            }
        }
    }
}

/// Why the vector lane can or cannot sweep an entry's paragraphs —
/// search takes the `Ready` arm and silently skips the rest; explain
/// names them in its [`VectorLaneReport`] (which carries the
/// provider-configured distinction itself).
enum PassageVectorGate {
    Disabled,
    Empty,
    Unreadable,
    ModelChanged { stored: String, current: String },
    Ready(Arc<PassageVectorStore>),
}

/// How many candidates the semantic resolve tier serves — the cap
/// [`AppState::semantic_resolve`] truncates to, and the one its
/// explain twin reports when a floor-passing name still missed.
pub(crate) const SEMANTIC_RESOLVE_LIMIT: usize = 5;

/// The gloss lane's side of a resolve explanation:
/// [`VectorLaneReport`]'s shape for the resolve tiers, told apart
/// where `semantic_resolve` deliberately folds — provider off, model
/// changed, and nothing embedded all answer the same empty list there.
#[cfg_attr(test, derive(Debug))]
pub(crate) enum GlossLaneReport {
    /// No embedding provider is configured.
    Off,
    /// The gloss sidecar's vectors belong to another model; the next
    /// refresh discards and re-embeds them.
    ModelChanged { stored: String, current: String },
    /// The gloss sidecar's vectors have a different dimension than the
    /// provider now answers — every cosine would be `similarity`'s
    /// silent 0.0, so the sweep is refused and named instead (#133);
    /// the next refresh discards and re-embeds them.
    WidthChanged { stored: usize, current: usize },
    /// The namespace holds no gloss vectors yet — no refresh has run
    /// (or none since this `context` gained its vocabulary).
    EmptyTable,
    /// The provider refused the cue.
    QueryEmbeddingFailed(String),
    /// The sweep could run: the floor in effect, the expected name's
    /// own gloss cosine (`None` when it has no vector yet — added
    /// after the last refresh), its 1-based rank among the `passing`
    /// floor-clearing candidates, and the tier's serving `cap`.
    Ran {
        floor: f32,
        cosine: Option<f32>,
        rank: Option<usize>,
        passing: usize,
        cap: usize,
    },
}

/// What one passage embedding refresh accomplished: rows newly
/// embedded, rows now in the sidecar, and rows the per-`context` limit
/// cut off. Text rows and doc2query question rows count alike in all
/// three — the limit itself is row-denominated, so `skipped_over_limit`
/// is exactly how far it fell short, not a paragraph count.
#[derive(Debug)]
pub struct PassageRefreshOutcome {
    pub embedded: usize,
    pub total: usize,
    pub skipped_over_limit: usize,
}

/// What `GET /contexts/{id}/embeddings` serves: the provider this
/// server is configured to call beside the (model, width) identity
/// each vector sidecar actually carries. The facts a calibration
/// report ties its floor to (#131) — and the state an operator reads
/// after a model switch without provoking a search (#133 refuses
/// mismatched vectors at serve time; this names the standing state).
#[derive(Debug, Serialize)]
pub struct EmbeddingsStatus {
    /// The configured embedding model — `None` when embeddings are off.
    pub provider_model: Option<String>,
    /// The gloss sidecar; absent until a refresh has embedded a gloss.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub glosses: Option<GlossSidecarStatus>,
    /// The passage sidecar; absent until a refresh has embedded a row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passages: Option<PassageSidecarStatus>,
}

/// The gloss vector sidecar's identity and size.
#[derive(Debug, Serialize)]
pub struct GlossSidecarStatus {
    pub model: String,
    /// The one width every stored row shares (the uniformity invariant
    /// `VectorStore::width` documents).
    pub width: usize,
    pub concepts: usize,
    pub labels: usize,
}

/// The passage vector sidecar's identity and size.
#[derive(Debug, Serialize)]
pub struct PassageSidecarStatus {
    pub model: String,
    pub width: usize,
    pub rows: usize,
}

/// The behavioral knobs [`AppState::boot_with`] takes as one struct:
/// the list only grows with the server, and a test that wants ONE knob
/// should not have to name seven.
pub struct BootOptions {
    pub wal_enabled: bool,
    /// Whether import batches open/clear the durable batch-open marker
    /// — see the field on [`BootConfig`] for who may turn this off and
    /// why. Opening is what this gates; a completed batch still clears
    /// any stale marker a previous marker-enabled run left behind.
    pub import_markers_enabled: bool,
    pub wal_max_bytes: usize,
    pub passages_wal_max_bytes: usize,
    /// Whether paragraphs get embedded at all (`TAGURU_EMBED_PASSAGES`,
    /// default off): a corpus is orders of magnitude more text than its
    /// glosses, so the spend is opt-in even where gloss embedding is on.
    pub embed_passages: bool,
    pub passage_vector_limit: usize,
    pub embed_parallel: usize,
    pub default_semantic_floor: Option<f32>,
    /// Whether (and how much of) the per-`context` gauge families the
    /// scrape carries — see [`PerContextMetrics`]. Off skips the
    /// flush-time disk sweeps entirely, not just the render.
    pub per_context_metrics: PerContextMetrics,
    /// Ratio-triggered auto-compaction (issue #135): `Some(ratio)`
    /// makes each flusher tick compact the worst `context` whose dead
    /// ratio strictly exceeds `ratio` (at most one per tick, behind
    /// the heavy-ops permit its caller takes); `None` restores the
    /// manual-only posture. Defaults on at
    /// [`DEFAULT_AUTO_COMPACT_RATIO`], matching the passages store's
    /// own unasked self-compaction.
    pub auto_compact: Option<f64>,
    /// Per-`context` storage/cache ceilings (issue #136), keyed by
    /// `context` name. Empty means no `context` is capped — the default,
    /// and the only shape the offline commands ever pass.
    pub context_quotas: HashMap<String, ContextQuota>,
    /// Present when replication is on: the shipper's progress map,
    /// consulted (never waited on) before the graph lane's
    /// housekeeping WAL reset so that shipped stream stays gapless —
    /// see [`crate::ship::ShipProgress::allows_reset`], and the
    /// `StateInner` field's doc for why the passage lane's reset
    /// deliberately does not consult it.
    pub(crate) ship_progress: Option<Arc<crate::ship::ShipProgress>>,
    /// Present when this boot hydrates lazily from the bucket (issue
    /// #128): boot registers the manifest's `contexts` alongside the
    /// scanned ones, and every load materializes its family through
    /// [`crate::hydrate::Hydrator::ensure_context`] first.
    pub(crate) hydrator: Option<Arc<crate::hydrate::Hydrator>>,
    /// Present under `serve --replica` (issue #129): reads only, the
    /// tailer owns the disk — see the `StateInner` field.
    pub(crate) replica: Option<Arc<crate::replica::ReplicaInfo>>,
    /// The optional evidence reranker (#307, ADR 0006 §12); `None`
    /// keeps `POST /contexts/{id}/evidence` fully deterministic, at
    /// no network or credential cost. Bundled into `BootOptions`
    /// (rather than `boot_with`'s own positional parameter, the way
    /// `embedder` is) so the many tests that construct
    /// `BootOptions { .., ..Default::default() }` for an unrelated knob
    /// need no changes.
    pub(crate) reranker: Option<Arc<dyn EvidenceReranker>>,
    /// The data directory's lock, when the caller already holds it.
    pub(crate) dir_lock: Option<fs::File>,
}

impl Default for BootOptions {
    fn default() -> Self {
        Self {
            wal_enabled: true,
            import_markers_enabled: true,
            wal_max_bytes: DEFAULT_WAL_MAX_BYTES,
            passages_wal_max_bytes: DEFAULT_PASSAGES_WAL_MAX_BYTES,
            embed_passages: false,
            passage_vector_limit: DEFAULT_PASSAGE_VECTOR_LIMIT,
            embed_parallel: 1,
            default_semantic_floor: None,
            per_context_metrics: PerContextMetrics::Off,
            auto_compact: Some(DEFAULT_AUTO_COMPACT_RATIO),
            context_quotas: HashMap::new(),
            ship_progress: None,
            hydrator: None,
            replica: None,
            reranker: None,
            dir_lock: None,
        }
    }
}

impl BootConfig {
    pub fn from_env() -> Self {
        Self {
            data_dir: PathBuf::from(
                std::env::var("TAGURU_DATA_DIR").unwrap_or_else(|_| "data".into()),
            ),
            cache_bytes: crate::env::env_number("TAGURU_CACHE_BYTES", DEFAULT_CACHE_BYTES),
            // The WAL closes the flush-interval loss window; opting out
            // (TAGURU_WAL=0) restores the old posture for benchmarks or
            // explicit risk acceptance.
            wal_enabled: crate::env::env_bool("TAGURU_WAL", true),
            // Deliberately not environment-driven (see the field doc):
            // opting out is only sound for a host whose recovery is
            // "re-run the import", which is a property of the calling
            // code, not of a deployment.
            import_markers_enabled: true,
            // Backstop for a persistently failing flush: past this,
            // writes are refused rather than growing the log without
            // bound (0 = no cap).
            wal_max_bytes: crate::env::env_number("TAGURU_WAL_MAX_BYTES", DEFAULT_WAL_MAX_BYTES),
            // The passage log's own backstop; it only engages when
            // compaction is demonstrably stuck (see PassageStore).
            passages_wal_max_bytes: crate::env::env_number(
                "TAGURU_PASSAGES_WAL_MAX_BYTES",
                DEFAULT_PASSAGES_WAL_MAX_BYTES,
            ),
            // Paragraph embedding is opt-in on top of the provider
            // being configured — a corpus is orders of magnitude more
            // text than its glosses.
            embed_passages: crate::env::env_bool("TAGURU_EMBED_PASSAGES", false),
            passage_vector_limit: crate::env::env_number(
                "TAGURU_PASSAGE_VECTOR_LIMIT",
                DEFAULT_PASSAGE_VECTOR_LIMIT,
            ),
            // Worker threads dispatching each 128-item embedding chunk to
            // the provider concurrently; 1 keeps the old strictly-
            // sequential behavior. Raise to match the provider's rate
            // limit, not the machine's core count. `=0` is rejected
            // loudly (issue #563 item 5) rather than silently
            // rewritten — see `resolve_embed_parallel`'s doc.
            embed_parallel: crate::env::resolve_embed_parallel(crate::env::env_number(
                "TAGURU_EMBED_PARALLEL",
                1,
            )),
            // The right semantic floor is a property of the embedding
            // model (cosine bands differ per model), so its
            // recalibration lives beside TAGURU_EMBED_MODEL rather
            // than on every context.
            semantic_floor: crate::env::env_floor("TAGURU_SEMANTIC_FLOOR"),
            per_context_metrics: crate::env::env_per_context_metrics("TAGURU_METRICS_PER_CONTEXT"),
            // Default on, like the passages store's own self-compaction;
            // TAGURU_AUTO_COMPACT=0 restores the manual-only posture.
            auto_compact: crate::env::env_auto_compact(
                "TAGURU_AUTO_COMPACT",
                "TAGURU_AUTO_COMPACT_RATIO",
            ),
            // Serve assigns the parsed TAGURU_CONTEXT_QUOTAS after this;
            // the offline commands keep it empty (see the field's doc).
            context_quotas: HashMap::new(),
        }
    }

    /// [`AppState::boot_with`], parameterized by this configuration.
    /// `ship_progress` and `hydrator` are present only under `serve`
    /// with replication on — the offline commands (import, export,
    /// compact) pass `None` and their writes reach the bucket through
    /// the next serve's baseline sync.
    pub fn boot(
        &self,
        embedder: Option<Arc<dyn EmbeddingProvider>>,
        reranker: Option<Arc<dyn EvidenceReranker>>,
        ship_progress: Option<Arc<crate::ship::ShipProgress>>,
        hydrator: Option<Arc<crate::hydrate::Hydrator>>,
        replica: Option<Arc<crate::replica::ReplicaInfo>>,
        dir_lock: Option<fs::File>,
    ) -> io::Result<AppState> {
        AppState::boot_with(
            self.data_dir.clone(),
            self.cache_bytes,
            embedder,
            BootOptions {
                wal_enabled: self.wal_enabled,
                import_markers_enabled: self.import_markers_enabled,
                wal_max_bytes: self.wal_max_bytes,
                passages_wal_max_bytes: self.passages_wal_max_bytes,
                embed_passages: self.embed_passages,
                passage_vector_limit: self.passage_vector_limit,
                embed_parallel: self.embed_parallel,
                default_semantic_floor: self.semantic_floor,
                per_context_metrics: self.per_context_metrics,
                auto_compact: self.auto_compact,
                context_quotas: self.context_quotas.clone(),
                ship_progress,
                hydrator,
                replica,
                reranker,
                dir_lock,
            },
        )
    }
}

/// How often [`AppState::enforce_budget`] forces a real sweep
/// regardless of its cheap gate — every Nth budget operation. This
/// bounds how stale two independent things may get between forced
/// sweeps: `StateInner::resident_estimate` (vector/passage/BM25
/// residency drifts between per-entry recounts, which only keep the
/// GRAPH term exact) and `StateInner::budget_saturated`. 64 buys back
/// the O(`contexts`) sweep — a snapshot plus five lock acquisitions per
/// `context` — that ran on EVERY request before the gate existed, while
/// keeping the worst-case unbudgeted cache overshoot to one sweep
/// period of growth. It is wrong in either direction if the workload's
/// shape changes: a deployment whose `contexts` each hold hundreds of
/// MiB of untracked vector bytes wants it smaller (64 ops of drift can
/// itself exceed the whole budget), and one with tens of thousands of
/// registered `contexts` wants it larger (the sweep itself becomes the
/// cost being amortized).
const BUDGET_SWEEP_PERIOD: u64 = 64;

/// Shared server state: the data directory, the cache budget, and the
/// `context` registry.
#[derive(Clone)]
pub struct AppState(Arc<StateInner>);

/// Holds the server open-for-maintenance for as long as it lives —
/// acquired through [`AppState::try_enter_maintenance`], released by
/// `Drop` on every exit path (normal return, an early `?`, or a panic
/// unwind) so a wedged sweep can never leave the flag stuck.
pub struct MaintenanceGuard(AppState);

impl Drop for MaintenanceGuard {
    fn drop(&mut self) {
        self.0.metrics().exit_maintenance();
    }
}

/// Floor for the semantic entry tier when neither the call, the
/// `context`, nor the server (`TAGURU_SEMANTIC_FLOOR`) sets one.
/// Calibrated against text-embedding-3-large with GLOSSED names
/// (name + graph `context`): true matches land at ~0.44–0.58 — jargon
/// paraphrases included (醸造責任者×杜氏 0.53, 質問形「酒造りの責任者は誰」
/// 0.58, アップル×りんご 0.45) — while the noise band drops to ~0.17
/// (自動車×杜氏グロス 0.09, 自動車×りんごグロス 0.17), far better
/// separated than bare names ever were. 0.35 admits the weakest true
/// matches with ~2× margin over noise.
///
/// The right floor is a property of the EMBEDDING MODEL, not of any
/// `context`: amazon.titan-embed-text-v2 (512d), for one, puts Japanese
/// true matches at ~0.2–0.3 over a ~0.15 noise band, so 0.35 silently
/// discards its correct answers — that deployment wants
/// `TAGURU_SEMANTIC_FLOOR≈0.2` next to its `TAGURU_EMBED_MODEL`.
const DEFAULT_SEMANTIC_FLOOR: f32 = 0.35;

/// The in-memory `context` table: entries keyed by id — the one key the
/// wire addresses `contexts` by (#964) — plus a name index that keeps
/// the directory listing in name order and serves the few name-boundary
/// lookups left (tests and the offline `taguru-code sync`). Names are
/// display strings and NOT unique (issue #961 decision 1): the index
/// holds every id a name maps to, and [`ContextTable::resolve`] refuses
/// an ambiguous name explicitly rather than picking one. Duplicates are
/// ordinary — `POST /contexts` of a name already in use mints a second
/// `context`, a rename may land on a taken name, and two sidecars are
/// free to record the same display name — so this table must represent
/// them. Both maps are BTreeMaps so the directory listing (and
/// `directory_page`'s keyset seek) stays in name order for free — ties
/// broken by id, deterministically.
#[derive(Default)]
struct ContextTable {
    by_id: BTreeMap<String, Arc<Entry>>,
    /// name → the ids carrying it. Invariant: never holds an empty
    /// set — a remove that drains a name removes the name.
    by_name: BTreeMap<String, BTreeSet<String>>,
}

/// [`ContextTable::resolve`]'s outcome: a name maps to one `context`,
/// none, or — names being display strings, not keys — several.
enum NameResolution<'table> {
    One(&'table Arc<Entry>),
    None,
    /// How many `contexts` share the name. The caller reports it as an
    /// explicit refusal, never as a plain "not found" and never by
    /// picking one.
    Ambiguous(usize),
}

impl ContextTable {
    /// Registers `entry` under its own id and `name`. The id must not
    /// already be present (ids are minted, never reused).
    fn insert(&mut self, name: &str, entry: Arc<Entry>) {
        let id = entry.id.clone();
        self.by_name
            .entry(name.to_string())
            .or_default()
            .insert(id.clone());
        self.by_id.insert(id, entry);
    }

    /// The exactly-one entry `name` maps to, or why there is no such
    /// thing. Every by-name access path goes through this, so no call
    /// site can quietly pick one of several same-named `contexts`.
    fn resolve(&self, name: &str) -> NameResolution<'_> {
        let Some(ids) = self.by_name.get(name) else {
            return NameResolution::None;
        };
        match ids.len() {
            0 => NameResolution::None,
            1 => {
                let id = ids.iter().next().expect("len checked");
                match self.by_id.get(id) {
                    Some(entry) => NameResolution::One(entry),
                    None => NameResolution::None,
                }
            }
            several => NameResolution::Ambiguous(several),
        }
    }

    /// [`Self::resolve`] flattened to the unambiguous hit — the shape
    /// most internal callers want, with the ambiguous case logged
    /// (once per call) instead of silently folded into "not found".
    fn unique(&self, name: &str) -> Option<&Arc<Entry>> {
        match self.resolve(name) {
            NameResolution::One(entry) => Some(entry),
            NameResolution::None => None,
            NameResolution::Ambiguous(count) => {
                tracing::warn!(
                    name,
                    count,
                    "context name is ambiguous; refusing to pick one (addressable again once \
                     paths take ids, #964)"
                );
                None
            }
        }
    }

    /// Whether any `context` carries `name` (test fixtures' existence
    /// check; no production path judges existence by name any more).
    #[cfg(test)]
    fn contains_name(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    /// Whether a `context` is registered under `id` — the group
    /// records' membership check (their members are ids, #965).
    fn contains_id(&self, id: &str) -> bool {
        self.by_id.contains_key(id)
    }

    /// The entry registered under `id`, if any — the replica tailer's
    /// lookup (its manifest speaks stems, which ARE ids).
    fn get_id(&self, id: &str) -> Option<&Arc<Entry>> {
        self.by_id.get(id)
    }

    /// Unregisters `id`, unindexing it from `name` (the caller's
    /// current reading of the entry's display name). Falls back to a
    /// scan when `name` does not index `id` — a rename racing the
    /// caller's read — so a removed entry can never leak an index row.
    fn remove_id(&mut self, id: &str, name: &str) -> Option<Arc<Entry>> {
        let entry = self.by_id.remove(id)?;
        let indexed_under_name = self.by_name.get(name).is_some_and(|ids| ids.contains(id));
        if indexed_under_name {
            self.unindex(name, id);
        } else if let Some(actual) = self
            .by_name
            .iter()
            .find_map(|(name, ids)| ids.contains(id).then(|| name.clone()))
        {
            self.unindex(&actual, id);
        }
        Some(entry)
    }

    /// The name currently indexing `id`, by reverse scan of the name
    /// index — O(names), for the rare paths (delete) that hold the
    /// registry lock and so must NOT read `EntryInner::name` (the
    /// entry lock is never taken under this table's lock).
    fn name_of(&self, id: &str) -> Option<String> {
        self.by_name
            .iter()
            .find_map(|(name, ids)| ids.contains(id).then(|| name.clone()))
    }

    /// Drops `id` from `name`'s index set, dropping the set when it
    /// drains — the shared bookkeeping half of remove and rename.
    fn unindex(&mut self, name: &str, id: &str) {
        if let Some(ids) = self.by_name.get_mut(name) {
            ids.remove(id);
            if ids.is_empty() {
                self.by_name.remove(name);
            }
        }
    }

    /// Moves `id` from `from`'s index set to `to`'s — the rename's
    /// whole in-memory footprint besides `EntryInner::name` itself.
    fn reindex(&mut self, id: &str, from: &str, to: &str) {
        self.unindex(from, id);
        self.by_name
            .entry(to.to_string())
            .or_default()
            .insert(id.to_string());
    }

    fn len(&self) -> usize {
        self.by_id.len()
    }

    /// Every entry in `(name, id)` order — the directory listing's
    /// iteration. The name is the index's copy: it trails
    /// `EntryInner::name` only inside a rename's window (sidecar
    /// written, index not yet moved), and `Entry::rename` serializes
    /// renames so each `context` holds exactly one index row whatever
    /// the interleaving.
    fn iter_named(&self) -> impl Iterator<Item = (&String, &Arc<Entry>)> {
        let by_id = &self.by_id;
        self.by_name.iter().flat_map(move |(name, ids)| {
            ids.iter()
                .filter_map(move |id| by_id.get(id).map(|entry| (name, entry)))
        })
    }

    /// Every entry, id-keyed and unordered by name — for sweeps that
    /// touch all entries without caring what they are called.
    fn values(&self) -> impl Iterator<Item = &Arc<Entry>> {
        self.by_id.values()
    }

    /// One keyset page: up to `limit` entries strictly after the
    /// `(name, id)` cursor, in `(name, id)` order — `directory_page`'s
    /// seek. A cursor with no id means "past the whole name group"
    /// (the pre-#964 semantics `after` alone keeps); with an id it
    /// lands inside a group of same-named `contexts`, which is what
    /// makes paging over duplicate names lossless.
    fn range_named(
        &self,
        after_name: Option<&str>,
        after_id: Option<&str>,
        limit: usize,
    ) -> Vec<(String, Arc<Entry>)> {
        use std::ops::Bound;
        let by_id = &self.by_id;
        let start = match (after_name, after_id) {
            (Some(name), Some(_)) => Bound::Included(name),
            (Some(name), None) => Bound::Excluded(name),
            (None, _) => Bound::Unbounded,
        };
        self.by_name
            .range::<str, _>((start, Bound::Unbounded))
            .flat_map(move |(name, ids)| {
                ids.iter().filter_map(move |id| {
                    by_id.get(id).map(|entry| (name.clone(), Arc::clone(entry)))
                })
            })
            .skip_while(move |(name, entry)| match (after_name, after_id) {
                (Some(after_name), Some(after_id)) => {
                    (name.as_str(), entry.id.as_str()) <= (after_name, after_id)
                }
                _ => false,
            })
            .take(limit)
            .collect()
    }
}

struct StateInner {
    data_dir: PathBuf,
    /// The advisory exclusive lock that makes this process the data
    /// directory's single writer — held (never read) for the whole
    /// life of the state, released by the OS when the last clone
    /// drops or the process dies. See [`lock_data_dir`].
    _dir_lock: fs::File,
    /// Resident-bytes budget for unpinned hot `contexts`, enforced after
    /// every operation by evicting least-recently-used `contexts`. The
    /// most recently used `context` is never evicted, so one `context`
    /// larger than the whole budget still works — it just stays alone.
    cache_bytes: usize,
    registry: RwLock<ContextTable>,
    /// Groups: bundles of `context` ids and child-`group` ids (a
    /// shallow DAG, at most [`groups::MAX_GROUP_DEPTH`] `groups` tall and
    /// never cyclic, each set at most [`groups::MAX_GROUP_MEMBERS`]
    /// ids), each persisted as one `{id}.group` file and indexed by name
    /// beside the id map. Small enough
    /// to stay resident in full, so one lock over the whole map
    /// suffices — and it is held across the record's own fsync on
    /// writes. That fsync therefore stalls `group` READS too (the
    /// directory, and any search that names a `group`) — briefly, and
    /// only when a `group` write is in flight — but never a `context`
    /// operation: a request that names no `group` never touches this
    /// lock (the cross-`context` searches skip `group` resolution for an
    /// empty list). The name index keeps the directory listing in name
    /// order for free.
    groups: RwLock<GroupTable>,
    /// Logical clock behind `Entry::last_touch`.
    clock: AtomicU64,
    /// The optional semantic entry tier; `None` keeps resolve purely
    /// lexical.
    embedder: Option<Arc<dyn EmbeddingProvider>>,
    /// The provider's circuit breaker, when it carries one (the HTTP
    /// provider does; test mocks do not): [`AppState::timed_embed`]'s
    /// pre-flight gate, and the source of the
    /// `taguru_embedding_breaker_*` series on /metrics. A clone of the
    /// breaker the provider itself consults — one shared state, two
    /// readers.
    embed_breaker: Option<crate::embedding::EmbedBreaker>,
    /// The optional evidence reranker (#307, ADR 0006 §12); `None`
    /// keeps `POST /contexts/{id}/evidence` selection fully
    /// deterministic.
    reranker: Option<Arc<dyn EvidenceReranker>>,
    /// The reranker's own circuit breaker, mirroring `embed_breaker`'s
    /// shared-clone shape — one instance the provider consults and the
    /// registry reads for `taguru_rerank_breaker_*` on /metrics.
    rerank_breaker: Option<crate::breaker::ProviderBreaker>,
    /// Fallback semantic floor when neither the call nor the `context`
    /// sets one — the server default ([`DEFAULT_SEMANTIC_FLOOR`] unless
    /// `TAGURU_SEMANTIC_FLOOR` recalibrates it for the configured
    /// embedding model).
    default_semantic_floor: f32,
    /// Process-lifetime cache of cue embeddings — an LLM client repeats
    /// query wording, and every hit saves a provider round trip on the
    /// fallback path. The model is fixed at boot, but its width is not:
    /// see [`AppState::cue_vector`].
    cue_cache: Mutex<CueCache>,
    /// The output width the provider most recently produced, and when
    /// — shared across every `context` because the width is a property
    /// of the PROVIDER, not of any one `context`'s data. Lets a refresh
    /// skip its width probe (`embeddings.rs`) when a recent-enough
    /// observation already agrees with what is carried, instead of
    /// paying a provider round trip on every no-op pass. See
    /// [`AppState::provider_width_recently_confirmed`].
    observed_embed_width: Mutex<Option<(std::time::Instant, usize)>>,
    /// The exact-match retrieval cache (issue #150): an identical
    /// request against an identical corpus state answers from the
    /// stored response. Unlike `cue_cache`, validity is
    /// corpus-dependent, so every key carries the targets' revision
    /// lanes and identity — see the module doc.
    retrieval_cache: Mutex<retrieval_cache::RetrievalCache>,
    /// The semantic retrieval tier (issue #153): equivalence claims
    /// that rewrite a paraphrased passage query onto its canonical's
    /// exact-cache key. Holds no payloads and needs no invalidation —
    /// see the module doc. Off unless
    /// `TAGURU_SEMANTIC_CACHE_THRESHOLD` is set.
    semantic_cache: Mutex<semantic_cache::SemanticCache>,
    /// The shared observability registry; every `AppState` clone —
    /// handlers, middleware, the flusher task — increments the same
    /// counters.
    metrics: Metrics,
    /// Whether acknowledged graph writes are staged in the per-`context`
    /// WAL before they apply. Off restores the pre-WAL posture:
    /// durability bounded by the flush interval. Replay always runs
    /// regardless — a log left behind by an earlier WAL-enabled run
    /// must never be ignored.
    wal_enabled: bool,
    /// Whether import batches open the durable batch-open marker
    /// before their first mutation. Off only for an idempotent offline
    /// importer (see [`BootConfig::import_markers_enabled`]);
    /// [`AppState::clear_import_marker`] stays active either way, so a
    /// completed batch still heals a stale marker a marker-enabled run
    /// left behind.
    import_markers_enabled: bool,
    /// Per-`context` ceiling on the log (`TAGURU_WAL_MAX_BYTES`, 0 =
    /// unlimited). The log only truncates after a successful image
    /// save, so a persistently failing flush would otherwise grow it
    /// without bound; past the cap new writes are refused
    /// ([`AccessError::Unpersisted`]) instead.
    wal_max_bytes: usize,
    /// Same backstop for each `context`'s passage log
    /// (`TAGURU_PASSAGES_WAL_MAX_BYTES`, 0 = unlimited), handed to the
    /// store on load; it refuses stores only when compaction is
    /// demonstrably stuck.
    passages_wal_max_bytes: usize,
    /// Whether paragraphs get embedded (`TAGURU_EMBED_PASSAGES`) and
    /// how many per `context` at most (`TAGURU_PASSAGE_VECTOR_LIMIT`).
    embed_passages: bool,
    passage_vector_limit: usize,
    /// Worker threads dispatching each 128-item embedding chunk to the
    /// provider concurrently (`TAGURU_EMBED_PARALLEL`, default 1 = the
    /// old strictly-sequential behavior). Raise to match the provider's
    /// rate limit, not the machine's core count — ureq's calls are
    /// synchronous, so this is the only lever for provider-side
    /// concurrency. Sizes both the outer per-`context` worker pool (the
    /// flush tick's `parallel_map`) and the inner per-chunk one
    /// (`dispatch_chunks_concurrently`); `embed_provider_slots` below is
    /// what keeps those two from multiplying past it.
    embed_parallel: usize,
    /// The actual global ceiling on concurrent provider calls from a
    /// refresh — sized to `embed_parallel`, acquired around every
    /// `timed_embed_for_refresh` call. Refresh dispatch is nested (the
    /// flush tick's per-`context` pool fans out into each `context`'s own
    /// per-chunk pool), so without this a busy tick could reach
    /// `embed_parallel²` concurrent calls; this permit is what makes
    /// `embed_parallel` the true process-wide bound the field above
    /// documents. Query-time embedding (`cue_vector`) does not draw
    /// from this pool — a single ad hoc call per search request was
    /// never part of the multiplication this bounds, and gating it here
    /// would queue interactive searches behind bulk refresh work.
    embed_provider_slots: Semaphore,
    /// Whether (and how much of) the per-`context` gauge families the
    /// scrape carries (`TAGURU_METRICS_PER_CONTEXT`, issue #137). Read
    /// twice: [`AppState::refresh_disk_usage`] skips its stat sweep on
    /// `Off` — unless a declared storage quota needs it — and
    /// `gauge_snapshot` collects rows (and applies `Top`'s cut) for
    /// anything else.
    per_context_metrics: PerContextMetrics,
    /// The auto-compaction trigger (`TAGURU_AUTO_COMPACT`, issue
    /// #135), read only by [`AppState::auto_compact_candidate`] —
    /// which the flusher tick calls; a replica never consults it
    /// because a replica runs no flusher at all.
    auto_compact: Option<f64>,
    /// Declared per-`context` ceilings (`TAGURU_CONTEXT_QUOTAS`, issue
    /// #136). Storage ceilings gate the three growth entrances
    /// ([`AppState::logged_write`], [`AppState::store_passages`], the
    /// admission each import batch passes once) and widen
    /// [`AppState::refresh_disk_usage`]'s sweep condition; cache
    /// ceilings reorder [`AppState::enforce_budget`]'s eviction. Both
    /// surface on the per-`context` gauge rows. Empty on every offline
    /// command and on a replica's storage side (writes are refused
    /// there before any gate) — though a replica's eviction ordering
    /// honors cache ceilings like anyone else's.
    context_quotas: HashMap<String, ContextQuota>,
    /// Present when replication is on. Consulted (one mutexed map
    /// read, never a wait) before the GRAPH lane's post-flush WAL
    /// reset, so the shipper reads that log's tail before it
    /// disappears. Deliberately NOT consulted by the passage lane's
    /// post-compaction reset: compaction is self-triggered from
    /// inside the write path by a ratio of `log_bytes`, or by a
    /// storage-quota gate, so deferring its reset would leave `log_bytes` high and re-fire a full
    /// snapshot rewrite on every subsequent store — putting a slow
    /// bucket back on the write path through the side door. The
    /// shipper's series-restart path (snapshot first, then a fresh
    /// series) keeps the passage lane restore-correct without any
    /// hook; the cost is only a briefly wider RPO window for records
    /// compacted away un-shipped, at compaction's cadence: low, except
    /// for a `context` near its storage quota. See
    /// [`crate::ship::ShipProgress`].
    ship_progress: Option<Arc<crate::ship::ShipProgress>>,
    /// Present when this boot hydrates lazily from the bucket (issue
    /// #128). Every family materializes through it exactly once,
    /// before its first load — `ensure_hot` and `entry_passages` for
    /// reads and writes, `delete`/`rename_context` (which also veto
    /// re-materialization) for the file-level operations.
    hydrator: Option<Arc<crate::hydrate::Hydrator>>,
    /// Present under `serve --replica` (issue #129): this process
    /// serves reads only, the tailer owns the data directory's
    /// contents, and every path that would persist locally-derived
    /// state (usage counters, a rebuilt BM25 sidecar, an eviction's
    /// passage compaction) stays memory-only — a replica's disk is a
    /// verified cache of the bucket manifest, and local writes would
    /// only diverge it into refetch churn. The value carries what the
    /// write-refusal names: the writer's URL and the bucket's fence
    /// holder.
    replica: Option<Arc<crate::replica::ReplicaInfo>>,
    unshipped_writes: Arc<crate::ship::UnshippedWrites>,
    /// Ids an [`AppState::create_if_absent`] is currently writing a
    /// family under — the import header's own id, or a derived one.
    /// Checked and inserted under the registry read guard so two
    /// racing at-most-one-per-id creates cannot both pass. Plain
    /// [`AppState::create`] needs no entry here: its id is minted on
    /// the spot, so nothing else can be working under it.
    pending_creates: Mutex<HashSet<String>>,
    /// Signalled whenever a `pending_creates` reservation is released:
    /// a create that lost the claim waits here for the winner to
    /// register (or fail) instead of answering before the context
    /// exists.
    creates_settled: parking_lot::Condvar,
    /// Ids an [`AppState::delete`] has unregistered but is still
    /// unlinking the files of. Inserted in the same registry write
    /// section that unregisters the id and released after the unlink
    /// loop; [`AppState::create_if_absent`] refuses an id in here
    /// (checked under the registry read guard, so the two cannot
    /// interleave) — otherwise a same-id recreate would write its
    /// fresh family into the tail of the delete's unlink loop and have
    /// it destroyed.
    pending_deletes: Mutex<HashSet<String>>,
    /// Running estimate of unpinned resident graph bytes — the cheap
    /// gate in front of the budget sweep. Adjusted by absolute
    /// per-entry recounts (see `EntryInner::counted_bytes`); the
    /// periodic full sweep reconciles it against measured reality
    /// (folding in vector stores, which are not tracked between
    /// sweeps). Signed so a transient over-subtraction cannot wrap.
    resident_estimate: AtomicI64,
    /// Operation counter behind [`BUDGET_SWEEP_PERIOD`]'s forced
    /// sweep — the bound on how stale the estimate can get.
    budget_ops: AtomicU64,
    /// Set when the last full sweep ran out of unpinned, non-`except`
    /// candidates before `total` fit under `cache_bytes` — an
    /// over-budget `context` too big to evict alongside `except` (or one
    /// whose save keeps failing), not measurement drift. Paired with
    /// `budget_saturated_except`: the cheap gate only treats this as a
    /// reason to skip a later off-beat sweep when that later call's
    /// `except` is the SAME name the saturated sweep recorded — a
    /// DIFFERENT `except` gets its own full sweep immediately, because
    /// excluding a different candidate can trivially resolve what
    /// excluding this one could not (an ordinary "just wrote to a
    /// `context` bigger than the whole budget" write followed by a read
    /// of any OTHER `context` must still evict promptly). Left set for
    /// the same `except` indefinitely, this would pin the cheap gate
    /// open forever for that one caller: [`BUDGET_SWEEP_PERIOD`]'s
    /// forced sweep re-evaluates it exactly like `resident_estimate`,
    /// so staleness for a genuinely stuck `except` is bounded the same
    /// way.
    budget_saturated: AtomicBool,
    /// The `except` name the last saturated sweep recorded — `None`
    /// exactly when `budget_saturated` is false. See its doc.
    budget_saturated_except: Mutex<Option<String>>,
}

/// An LRU-bounded map of cue → embedding: an LLM client repeats query
/// wording, and recency (not insertion order) is what predicts the next
/// hit. `CAP` bounds vector *count*, not bytes: at the cap it holds
/// `CAP` × dimensions × 4 bytes of vectors — ~12 MiB at 3072
/// dimensions (the largest first-party model), ~6 MiB at 1536 — plus
/// the cue strings themselves and `HashMap` overhead; dimension comes
/// from whatever the embedding provider returns, not a fixed constant.
/// Recency is tracked by a counter dedicated to this cache rather than
/// `AppState::clock` (documented for a different purpose) to keep the
/// two concerns apart.
///
/// 1024 separates "one client session's working set of distinct cue
/// wordings" (a few dozen to a few hundred phrasings, empirically,
/// across a resolve/explain session) from "every cue this process has
/// ever seen" — the former is what recency actually predicts, the
/// latter would just grow unboundedly and pay embedding-provider-sized
/// memory for entries that will never be asked again. It is too small
/// once a deployment's distinct cue vocabulary itself exceeds it: a
/// steady rise in embedding-provider call volume against a flat cache
/// hit rate is that symptom, and the fix is a larger `CAP`, not a
/// wider vector width.
#[derive(Default)]
struct CueCache {
    vectors: HashMap<String, (Arc<Vec<f32>>, u64)>,
    tick: u64,
    /// The dimension every resident vector was inserted at, `None`
    /// while empty. Never an EMPTY vector's width — `cue_vector`
    /// (issue #563 item 1) refuses to cache a provider's `Ok(vec![])`
    /// answer at all, so `insert` never sees a zero-length vector to
    /// begin with.
    width: Option<usize>,
    last_embedding_started: Option<std::time::Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CueAge {
    Current,
    PossiblyOutdated,
    Outdated,
}

struct StoredWidth {
    width: usize,
    replaced_at: Option<std::time::Instant>,
}

impl CueCache {
    const CAP: usize = 1024;

    fn get(&mut self, cue: &str) -> Option<Arc<Vec<f32>>> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.vectors.get_mut(cue)?;
        entry.1 = tick;
        Some(Arc::clone(&entry.0))
    }

    /// A read AND a recency event either way: an existing key gets its
    /// tick bumped in place (issue #563 item 3 — without this, a cue
    /// repeatedly re-resolved after its provider call still reads as
    /// "not recently touched" to the eviction below, and can be
    /// evicted while genuinely hot); a new key is admitted, evicting
    /// the least-recently-touched entry first if the cache is full.
    fn insert(&mut self, cue: String, vector: Arc<Vec<f32>>) {
        self.tick += 1;
        let tick = self.tick;
        // A stable width is what makes every resident vector
        // comparable to the same gloss/paragraph table it scores
        // against. A backend swap behind an unchanged model name (the
        // same hazard `embeddings.rs`'s gloss refresh already guards
        // against on the index side) would otherwise leave whichever
        // cues embedded before the swap silently stuck at
        // `similarity`'s width-mismatch 0.0 forever — invisible until
        // every one happens to be re-queried. Clearing on drift makes
        // the cache self-heal instead: every resident cue is forced to
        // re-embed behind its next query, all agreeing with the new
        // width from then on.
        if self.width.is_some_and(|width| width != vector.len()) {
            self.vectors.clear();
        }
        self.width = Some(vector.len());
        if let Some(entry) = self.vectors.get_mut(&cue) {
            entry.1 = tick;
            return;
        }
        if self.vectors.len() >= Self::CAP
            && let Some(oldest) = self
                .vectors
                .iter()
                .min_by_key(|(_, (_, tick))| *tick)
                .map(|(cue, _)| cue.clone())
        {
            self.vectors.remove(&oldest);
        }
        self.vectors.insert(cue, (vector, tick));
    }
}

impl AppState {
    /// Tombstones a write-locked entry: marks the slot `Deleted`,
    /// recounts its (now zero) footprint, clears the dirty flag, and
    /// drops every derived index (passages, BM25, paragraph vectors,
    /// term vectors) resident-only — their sidecars keep the
    /// last-saved state on disk, so at most a not-yet-persisted
    /// refresh is lost. The in-memory teardown `delete` and
    /// `drain_entry_for_rename` both need before their disk halves
    /// diverge (discard the state vs. carry it to a new name).
    ///
    /// Lock order: `inner` before `passages` before `vectors`, as
    /// documented on Entry — the caller holds `inner` across this
    /// call.
    ///
    /// Only `dirty` is cleared here — `flushing`, `vectors_save`,
    /// `passage_vectors_save`, `bm25_dirty`, `passages_embed_dirty`, and
    /// `usage_dirty` are left exactly as they were. Every current reader of those flags is
    /// safe regardless: each one either runs under this SAME write
    /// lock (which every caller already holds across this call, so
    /// nothing else can observe the in-between state), or re-checks
    /// the slot through [`Entry::lock_unless_deleted`]/
    /// [`Entry::read_unless_deleted`] before acting on the flag — and
    /// once this function has set the slot `Deleted`, those return
    /// `None`. In particular, a flush already mid-flight when this
    /// runs (past its unlocked staging window, `flushing` still true)
    /// re-locks via `lock_unless_deleted` to publish, finds `Deleted`,
    /// and resets `flushing` itself in its own backoff branch — this
    /// function does not need to race it. Do NOT "tidy" this by
    /// clearing the other flags too: nothing here needs it, and
    /// clearing `flushing` specifically, before that racing flush has
    /// actually reached its own re-lock, would advertise "no flush in
    /// flight" while its unlocked fsync is still genuinely running.
    ///
    /// `drain_entry_for_rename` additionally clears `usage_dirty`
    /// itself right after calling this — that is rename-specific (the
    /// usage counters are being carried to the new name's fresh
    /// entry, not discarded), not a gap in this function.
    fn tombstone_locked(&self, inner: &mut EntryInner, entry: &Entry) {
        inner.slot = Slot::Deleted;
        self.recount_entry(inner);
        entry.dirty.store(false, Ordering::Relaxed);
        *entry.passages.lock() = None;
        *entry.bm25.write() = None;
        *entry.passage_vectors.lock() = None;
        *entry.vectors.lock() = None;
    }

    /// The resident passage store, loaded on first access (the same
    /// lazy shape as [`AppState::entry_vectors`]). Callers hold the
    /// entry's read fence, so the load can never race the delete that
    /// removes the files. A load failure is an error, not an empty
    /// store: the snapshot and log hold acknowledged passages.
    fn entry_passages(
        &self,
        entry: &Entry,
        stem: &str,
    ) -> io::Result<Arc<crate::passages::PassageStore>> {
        let mut slot = entry.passages.lock();
        if let Some(store) = slot.as_ref() {
            return Ok(Arc::clone(store));
        }
        // A store whose last load failed is quarantined exactly like a
        // graph image (`ensure_hot`): answer the remembered refusal
        // while it is fresh instead of re-reading a broken snapshot on
        // every passage request.
        {
            let failure = entry.passages_load_failure.lock();
            if let Some((failed_at, refusal)) = &*failure
                && still_quarantined(failed_at)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{refusal} (quarantined after the failed load; the disk is \
                         retried at most every {}s)",
                        LOAD_FAILURE_RETRY.as_secs()
                    ),
                ));
            }
        }
        // Passages can be a context's very first touch (a passage
        // search needs no graph load), so the family hydrates here
        // too — idempotent with `ensure_hot`'s hook, and quarantined
        // the same way on failure.
        if let Some(hydrator) = &self.0.hydrator
            && let Err(error) = hydrator.ensure_context(stem)
        {
            let refusal = format!("passage family hydration failed: {error}");
            *entry.passages_load_failure.lock() =
                Some((std::time::Instant::now(), refusal.clone()));
            return Err(io::Error::new(io::ErrorKind::InvalidData, refusal));
        }
        // The live server heals a torn tail on load; the torn indicator
        // and the unverified-record count are for read-only inspection,
        // so drop them here.
        let (store, _torn, _unchecked) = crate::passages::PassageStore::load(
            passages_path(&self.0.data_dir, stem),
            &sources_path(&self.0.data_dir, stem),
            passages_wal_path(&self.0.data_dir, stem),
            self.0.passages_wal_max_bytes,
            true,
        )
        .inspect_err(|error| {
            *entry.passages_load_failure.lock() =
                Some((std::time::Instant::now(), error.to_string()));
        })?;
        *entry.passages_load_failure.lock() = None;
        // The load just replayed the log, so this is the exact
        // watermark — it catches a sidecar-seeded value up after a
        // crash, and every search loads the store before computing, so
        // a cache fill never keys on the stale seed.
        entry
            .passage_revision
            .fetch_max(store.watermark(), Ordering::Relaxed);
        let store = Arc::new(store.recording_in(&self.0.unshipped_writes));
        *slot = Some(Arc::clone(&store));
        Ok(store)
    }

    /// The optional evidence reranker (#307, ADR 0006 §12), cloned out
    /// so `assemble_evidence` can hold it across a `block_in_place`
    /// call without borrowing `self`. `None` on a server with no
    /// `TAGURU_RERANK_URL`/`_MODEL` configured — mirrors
    /// `embeddings_configured`'s "just check the `Option`" shape.
    pub(crate) fn reranker(&self) -> Option<Arc<dyn EvidenceReranker>> {
        self.0.reranker.clone()
    }

    /// Records one `rerank::drive` call's outcome and duration onto
    /// `taguru_rerank_outcomes_total`/`_duration_seconds` — the one
    /// place `assemble_evidence` needs to reach into `Metrics` for
    /// this feature, kept out of `rerank.rs` itself so that module
    /// stays as free of HTTP/registry concerns as `select.rs` (ADR
    /// 0006 §9's module doc) already is.
    pub(crate) fn record_rerank(&self, outcome: RerankOutcome) {
        self.0
            .metrics
            .record_rerank(outcome.token, outcome.duration);
    }

    /// One provider round trip, timed into the embed-latency histogram
    /// whatever the outcome — the ok/failed counters cannot tell a
    /// slow provider from a down one; the histogram can. An open
    /// circuit breaker refuses BEFORE the call and outside the timing:
    /// a short-circuit is not a provider round trip, and a burst of
    /// ~0s refusal samples would make a dead provider read as a fast
    /// one on the histogram.
    fn timed_embed(
        &self,
        embedder: &dyn EmbeddingProvider,
        texts: &[&str],
        purpose: EmbedPurpose,
        deadline: Deadline,
    ) -> Result<Vec<Vec<f32>>, String> {
        if let Some(breaker) = &self.0.embed_breaker
            && let Some(refusal) = breaker.refusal()
        {
            return Err(refusal);
        }
        let started = std::time::Instant::now();
        let outcome = embedder.embed(texts, purpose, deadline);
        self.0.metrics.record_embed_latency(started.elapsed());
        outcome
    }

    /// `timed_embed` for an [`EmbedPurpose::Index`] refresh call, plus
    /// the ok/failed refresh counters every refresh site needs recorded
    /// around it — the width probe below and each chunk dispatched by
    /// `embed_stale`/`refresh_passage_embeddings` all wrap this same
    /// pair.
    fn timed_embed_for_refresh(
        &self,
        embedder: &dyn EmbeddingProvider,
        texts: &[&str],
        deadline: Deadline,
    ) -> Result<Vec<Vec<f32>>, String> {
        // Held across the call, not just the dispatch: this is the one
        // choke point every refresh chunk funnels through regardless of
        // which context or which dispatch layer it came from, so it is
        // where the outer and inner worker pools' ceilings actually
        // become one global ceiling instead of two that multiply.
        let acquisition = self.0.embed_provider_slots.acquire_until(deadline);
        if acquisition.queued {
            self.0.metrics.record_embed_slot_wait();
        }
        let Some(_permit) = acquisition.permit else {
            // The permit never came, so the provider was never called
            // — this is a slot-queue timeout, not a provider failure,
            // but a refresh caller has no other outcome to report it
            // under than the deadline expiring (issue #563 item 4).
            self.0.metrics.record_embed_slot_timeout();
            self.0.metrics.record_embed_refresh(false);
            return Err(SlotDeadlineExceeded.to_string());
        };
        match self.timed_embed(embedder, texts, EmbedPurpose::Index, deadline) {
            Ok(vectors) => {
                self.0.metrics.record_embed_refresh(true);
                // Every refresh embed call — probe included — lands
                // here, so this is where the process-wide width
                // observation `provider_width_recently_confirmed`
                // reads gets refreshed, regardless of which context or
                // table asked.
                if let Some(width) = vectors.first().map(Vec::len) {
                    *self.0.observed_embed_width.lock() = Some((std::time::Instant::now(), width));
                }
                Ok(vectors)
            }
            Err(error) => {
                self.0.metrics.record_embed_refresh(false);
                Err(error)
            }
        }
    }

    /// Whether a refresh may skip its own width probe: the provider's
    /// most recently observed output width, from ANY `context`'s embed
    /// call, is both fresh (`WIDTH_OBSERVATION_TRUST`) and equal to
    /// `carried` — the width this refresh's own sidecar already holds.
    /// Deliberately one-sided: a stale-or-absent observation, or one
    /// that disagrees with `carried`, answers `false` and lets the
    /// caller fall back to spending an actual provider round trip —
    /// an unconfirmed skip could hide a real width change, but an
    /// unconfirmed probe only ever costs one extra call.
    fn provider_width_recently_confirmed(&self, carried: usize) -> bool {
        self.0
            .observed_embed_width
            .lock()
            .is_some_and(|(observed_at, width)| {
                width == carried && width_observation_fresh(&observed_at)
            })
    }

    /// Test-only: rewinds the remembered provider width observation so
    /// `WIDTH_OBSERVATION_TRUST` can elapse without the test sleeping
    /// through it — the same shape as `age_load_failures` below.
    #[cfg(test)]
    pub fn age_width_observation(&self, by: std::time::Duration) {
        if let Some((observed_at, _)) = &mut *self.0.observed_embed_width.lock() {
            *observed_at = observed_at
                .checked_sub(by)
                .expect("test ages within the Instant range");
        }
    }

    /// The query side of every embedding lookup: process cache first,
    /// provider (as [`EmbedPurpose::Query`]) on a miss. A cached vector
    /// that differs in width from the `stored` ones is embedded again when
    /// a refresh has seen the provider answer another width, or another
    /// process has replaced the stored vectors, since the last query
    /// embedding. If only the latter is known and the provider fails, the
    /// cached vector still answers. No lock is held across the provider
    /// call.
    fn cue_vector(
        &self,
        embedder: &dyn EmbeddingProvider,
        cue: &str,
        stored: Option<StoredWidth>,
        deadline: Deadline,
    ) -> Result<Arc<Vec<f32>>, String> {
        let (cached, last_embedding_started) = {
            let mut cache = self.0.cue_cache.lock();
            (cache.get(cue), cache.last_embedding_started)
        };
        let age = match (&cached, stored) {
            (Some(vector), Some(stored)) if stored.width != vector.len() => {
                self.cue_age(vector.len(), last_embedding_started, stored)
            }
            _ => CueAge::Current,
        };
        if let Some(vector) = &cached
            && age == CueAge::Current
        {
            // The one bit `taguru.embed` (the provider client span) has
            // no way to show, since it never opens on a cache hit: this
            // call resolved the query embedding without a round trip
            // (ADR 0008 §5). No cue text on the event — counts and
            // reasons only, per §8.
            tracing::info!(taguru.reason = "cue_cache_hit", "taguru.cache");
            return Ok(Arc::clone(vector));
        }
        let started = std::time::Instant::now();
        let embedded = self
            .timed_embed(embedder, &[cue], EmbedPurpose::Query, deadline)
            .and_then(|mut vectors| {
                let vector = vectors.pop().unwrap_or_default();
                // `Ok` but zero-length (a malformed provider response,
                // or an `unwrap_or_default` masking a shorter-than-
                // requested batch) is not a resolved embedding — caching
                // it here would be a PROCESS-LIFETIME poison: every
                // future search for this exact cue would silently score
                // 0.0 forever (`similarity`'s width-mismatch sentinel),
                // with no way to invalidate it short of a restart
                // (issue #563 item 1). Treat it as the resolve failure
                // it actually is instead.
                if vector.is_empty() {
                    return Err(format!(
                        "embedding provider returned an empty vector for the query cue \
                         (model {:?})",
                        embedder.model()
                    ));
                }
                Ok(vector)
            });
        match embedded {
            Ok(vector) => {
                self.0.metrics.record_embed_resolve(true);
                let vector = Arc::new(vector);
                let mut cache = self.0.cue_cache.lock();
                cache.insert(cue.to_string(), Arc::clone(&vector));
                cache.last_embedding_started = Some(started);
                Ok(vector)
            }
            Err(error) => {
                self.0.metrics.record_embed_resolve(false);
                cached
                    .filter(|_| age == CueAge::PossiblyOutdated)
                    .ok_or(error)
            }
        }
    }

    fn cue_age(
        &self,
        cached_width: usize,
        last_embedding_started: Option<std::time::Instant>,
        stored: StoredWidth,
    ) -> CueAge {
        let refresh_saw_another_width = self
            .0
            .observed_embed_width
            .lock()
            .filter(|&(_, width)| width != cached_width)
            .map(|(observed_at, _)| observed_at);
        if last_embedding_started < refresh_saw_another_width {
            CueAge::Outdated
        } else if last_embedding_started < stored.replaced_at {
            CueAge::PossiblyOutdated
        } else {
            CueAge::Current
        }
    }

    /// The paragraph vector sidecar, loaded on first use and held until
    /// refresh replaces it or eviction clears it.
    ///
    /// Mirrors `entry_vectors`'s quarantine (issue #677 item 3, see
    /// that function's doc): a genuine read failure is not cached into
    /// `passage_vectors`, only answered as an error, so the next call
    /// retries the disk once `LOAD_FAILURE_RETRY` has passed instead of
    /// serving a stale "empty" answer for the rest of this residency.
    fn entry_passage_vectors(
        &self,
        entry: &Entry,
        stem: &str,
    ) -> Result<Arc<PassageVectorStore>, String> {
        if let Some(store) = &*entry.passage_vectors.lock() {
            return Ok(Arc::clone(store));
        }
        let refusal = || vectors_unreadable("passage", &pvectors_path(&self.0.data_dir, stem));
        if quarantined(&entry.passage_vectors_load_failure) {
            return Err(refusal());
        }
        if let Err(error) = self.hydrated(stem) {
            if !crate::hydrate::is_waiting_for_the_registry(&error) {
                *entry.passage_vectors_load_failure.lock() = Some(std::time::Instant::now());
            }
            return Err(refusal());
        }
        let mut cached = entry.passage_vectors.lock();
        if let Some(store) = &*cached {
            return Ok(Arc::clone(store));
        }
        match PassageVectorStore::load_checked(&pvectors_path(&self.0.data_dir, stem)) {
            Ok(store) => {
                *entry.passage_vectors_load_failure.lock() = None;
                let store = Arc::new(store);
                *cached = Some(Arc::clone(&store));
                Ok(store)
            }
            Err(()) => {
                *entry.passage_vectors_load_failure.lock() = Some(std::time::Instant::now());
                Err(refusal())
            }
        }
    }

    fn hydrated(&self, stem: &str) -> io::Result<()> {
        match &self.0.hydrator {
            Some(hydrator) => hydrator.ensure_landed_once(stem),
            None => Ok(()),
        }
    }

    /// Folds freshly stored/retracted sources into the resident BM25
    /// index, if one exists (a cold index just rebuilds on its next
    /// search). Called with every passage-store lock RELEASED — the
    /// documented order for `Entry::bm25`.
    fn refresh_bm25(
        &self,
        entry: &Entry,
        store: &crate::passages::PassageStore,
        sources: &[String],
    ) {
        let mut guard = entry.bm25.write();
        let Some(index) = guard.as_mut() else {
            return;
        };
        // `!sources.is_empty()` used to be the dirty gate — wrong
        // whenever every `store.get` in this batch came back `None`
        // for a source `remove_source` had nothing live to tombstone
        // for (issue #563 item 2): the batch touched nothing, but the
        // sidecar still got rewritten on the next tick. `changed`
        // tracks whether anything in the index actually moved instead
        // — including the upsert arm: an empty or whitespace-only
        // record upserted for a source with nothing live to tombstone
        // either is index-inert too (caught in review on #574), so
        // `upsert_source`'s own return is trusted here, not assumed.
        let mut changed = false;
        for source in sources {
            changed |= match store.get(source) {
                Some(record) => index.upsert_source(source, &record),
                None => index.remove_source(source),
            };
        }
        if changed {
            entry.bm25_dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Advances a `context`'s config revision after an embedding refresh
    /// published vectors that differ from what was served before — and
    /// persists the sidecar so the bump survives a restart. Called
    /// AFTER the publish (never under the refresh's shared fence — this
    /// takes the entry's write lock), so a reader observing the new
    /// value always sees the new content; a failed sidecar write only
    /// lags the durable copy (healed by the next flush), never the
    /// served one. A tombstoned entry skips both halves: the delete
    /// owns the name and its files.
    fn bump_config_revision(&self, entry: &Entry) {
        let Some(mut guard) = entry.lock_unless_deleted() else {
            return;
        };
        let inner = &mut *guard;
        inner.config_revision += 1;
        // A replica's refresh state is its own ephemeral view; a local
        // sidecar write would diverge the cache the tailer owns.
        if self.is_replica() {
            return;
        }
        if let Err(error) = write_meta(
            &self.0.data_dir,
            &entry.id,
            &inner.name,
            &inner.meta,
            &inner.stats,
            &entry.usage.snapshot(),
            entry.sidecar_revision(inner, self.0.wal_enabled),
            inner.schema_digest.as_deref(),
        ) {
            tracing::warn!(
                "config revision for '{}' not persisted (lags until the next flush): {error}",
                entry.id
            );
        }
    }

    /// Runs a read-only operation on one `context`, loading it first if
    /// cold. A hot `context` is served under the SHARED lock, so
    /// concurrent reads of one `context` run in parallel — a long explore
    /// no longer makes every recall on the same `context` queue behind
    /// it. Only a cold load (and every write) takes the exclusive path;
    /// the cold load is real disk IO plus full-image validation, so it
    /// steps off the async runtime (see [`offload`]) — a post-restart
    /// burst of reads against distinct cold `contexts` must not consume
    /// the worker pool on synchronous loads.
    pub fn read_context<T>(
        &self,
        id: &str,
        operate: impl FnOnce(&Context) -> T,
    ) -> Result<T, AccessError> {
        let entry = self.resolved_id(id)?;
        // Fast path: already resident, shared lock, no exclusivity.
        {
            let inner = entry.inner.read();
            match &inner.slot {
                Slot::Hot(context) => {
                    self.0.metrics.record_cache_hit();
                    let result = operate(context);
                    drop(inner);
                    self.touch(&entry);
                    self.enforce_budget(&entry.id);
                    return Ok(result);
                }
                Slot::Deleted => return Err(AccessError::NotFound),
                Slot::Cold => {}
            }
        }
        // Slow path: load under the exclusive lock. ensure_hot
        // re-checks the slot, so losing the load race to a concurrent
        // reader is fine — its load counts as ours.
        let result = offload(|| {
            let mut inner = entry.lock_unless_deleted().ok_or(AccessError::NotFound)?;
            ensure_hot(
                &self.0.data_dir,
                &entry.id,
                &mut inner,
                &self.0.metrics,
                self.0.hydrator.as_deref(),
            )
            .map_err(AccessError::Load)?;
            self.recount_entry(&mut inner);
            Ok(operate(hot_context(&inner)))
        })?;
        self.touch(&entry);
        self.enforce_budget(&entry.id);
        Ok(result)
    }

    /// Test-only: rewinds any remembered load failure (graph image,
    /// passage store, and both vector sidecars) so the quarantine
    /// window can elapse without the test sleeping through it.
    #[cfg(test)]
    pub fn age_load_failures(&self, name: &str, by: std::time::Duration) {
        let entry = self
            .lookup_named(name)
            .expect("the context must be registered");
        if let Some((failed_at, _)) = &mut entry.inner.write().load_failure {
            *failed_at = failed_at
                .checked_sub(by)
                .expect("test ages within the Instant range");
        }
        if let Some((failed_at, _)) = &mut *entry.passages_load_failure.lock() {
            *failed_at = failed_at
                .checked_sub(by)
                .expect("test ages within the Instant range");
        }
        if let Some(failed_at) = &mut *entry.vectors_load_failure.lock() {
            *failed_at = failed_at
                .checked_sub(by)
                .expect("test ages within the Instant range");
        }
        if let Some(failed_at) = &mut *entry.passage_vectors_load_failure.lock() {
            *failed_at = failed_at
                .checked_sub(by)
                .expect("test ages within the Instant range");
        }
    }

    /// Runs a mutating operation on one `context`, loading it first if
    /// cold, and marks it dirty — the raw primitive under the tests.
    /// HTTP-reachable mutations go through [`AppState::logged_write`]
    /// instead so the WAL sees them; a test mutation was never
    /// acknowledged to any client, so it needs no log coverage and its
    /// durability is the flush it triggers.
    #[cfg(test)]
    pub fn write_context<T>(
        &self,
        name: &str,
        operate: impl FnOnce(&mut Context) -> T,
    ) -> Result<T, AccessError> {
        let entry = self.lookup_named(name).ok_or(AccessError::NotFound)?;
        let result = {
            let mut inner = entry.lock_unless_deleted().ok_or(AccessError::NotFound)?;
            ensure_hot(
                &self.0.data_dir,
                &entry.id,
                &mut inner,
                &self.0.metrics,
                self.0.hydrator.as_deref(),
            )
            .map_err(AccessError::Load)?;
            let result = operate(hot_context_mut(&mut inner));
            entry.dirty.store(true, Ordering::Relaxed);
            self.recount_entry(&mut inner);
            result
        };
        self.touch(&entry);
        self.enforce_budget(&entry.id);
        Ok(result)
    }

    /// Whether someone holds the entry's write lock right now.
    #[cfg(test)]
    pub(crate) fn entry_write_locked(&self, id: &str) -> bool {
        self.lookup_id(id)
            .is_some_and(|entry| entry.inner.try_read().is_none())
    }

    /// The entry registered under `id` — the data paths' lookup now
    /// that every `/contexts/{id}/…` route addresses `contexts` by id
    /// (#964).
    fn lookup_id(&self, id: &str) -> Option<Arc<Entry>> {
        self.0.registry.read().get_id(id).cloned()
    }

    /// [`Self::lookup_id`] for the data paths that report through
    /// [`AccessError`]: an unknown id is `NotFound` — ids are minted,
    /// never ambiguous.
    fn resolved_id(&self, id: &str) -> Result<Arc<Entry>, AccessError> {
        self.lookup_id(id).ok_or(AccessError::NotFound)
    }

    /// The exactly-one entry `name` maps to — the name-boundary
    /// lookup for the surfaces that still speak display names until
    /// #965 (cross-`context` search bodies, `group` membership) and
    /// for tests, which create by name. `None` for a missing OR
    /// ambiguous name (the index logs the ambiguous case).
    fn lookup_named(&self, name: &str) -> Option<Arc<Entry>> {
        self.0.registry.read().unique(name).cloned()
    }

    /// The id behind a display name, for the name-boundary callers
    /// (the import header, cross-`context` bodies) that then continue
    /// on the id-keyed data paths. `None` for a missing OR ambiguous
    /// name — the ambiguous case is logged by the index, and callers
    /// that must refuse it loudly have no wire name left to refuse:
    /// the server never resolves a name (#966), so only the offline
    /// `taguru-code sync` still calls this.
    #[allow(dead_code)] // the server binary resolves no names; taguru-code's sync does
    pub(crate) fn context_id_of(&self, name: &str) -> Option<String> {
        self.lookup_named(name).map(|entry| entry.id.clone())
    }

    /// The id — and so the file stem — of the `context` `name`
    /// resolves to. The bridge from wire names to file families for
    /// tests locating sidecars; `None` for a missing or ambiguous
    /// name.
    #[cfg(test)]
    pub(crate) fn stem_of(&self, name: &str) -> Option<String> {
        self.lookup_named(name).map(|entry| entry.id.clone())
    }

    /// Test-only: [`Self::stem_of`] with the unresolved name handed
    /// back verbatim — tests address `contexts` by the display names
    /// they created, and a name that resolves to nothing (a "ghost")
    /// must keep meaning "an id nothing answers to", not panic.
    #[cfg(test)]
    pub(crate) fn id_of(&self, name: &str) -> String {
        self.stem_of(name).unwrap_or_else(|| name.to_string())
    }

    /// The display name of the `context` whose id is `stem`, falling
    /// back to the stem itself when nothing is registered under it (a
    /// vanished lane, a stem mid-hydration) — the replication metric
    /// labels' bridge back from file stems to the names operators
    /// know (`taguru_replica_behind_seconds{context=...}` and its
    /// shipper-side twins), and the request paths' label for a
    /// `context` they hold only the id of.
    ///
    /// The `Arc` is cloned out and the registry guard dropped BEFORE
    /// the entry lock is taken (the module's locking contract): a cold
    /// load or compaction holding this entry's write lock for seconds
    /// must stall this one caller, not park it on the registry lock
    /// where every create and delete — and, behind those, every
    /// lookup of every `context` — would queue up after it.
    pub(crate) fn name_of_stem(&self, stem: &str) -> String {
        let entry = self.lookup_id(stem);
        entry.map_or_else(|| stem.to_string(), |entry| entry.inner.read().name.clone())
    }

    /// Every entry, cloned out under one short read lock — the sweeps'
    /// (flusher, evictor, gauges) iteration snapshot. Id-ordered; a
    /// sweep that wants a display name reads `EntryInner::name` under
    /// the entry lock it takes anyway.
    fn snapshot(&self) -> Vec<Arc<Entry>> {
        self.0.registry.read().values().cloned().collect()
    }

    /// Stamps the LRU clock on an entry after an operation.
    fn touch(&self, entry: &Entry) {
        entry.last_touch.store(
            self.0.clock.fetch_add(1, Ordering::Relaxed) + 1,
            Ordering::Relaxed,
        );
    }

    /// Recounts one entry's contribution to the resident estimate —
    /// absolute, not a delta, so repeated calls under the entry lock
    /// can never double-apply. Called wherever residency, size, or
    /// pinnedness can change: loads, writes, pin toggles, eviction,
    /// delete. Pinned entries count as zero — the budget covers
    /// unpinned residents only, and the gate must agree with the
    /// sweep on that or pinned-heavy deployments would sweep forever.
    fn recount_entry(&self, inner: &mut EntryInner) {
        let now = match (&inner.slot, inner.meta.pinned) {
            (Slot::Hot(context), false) => context.footprint(),
            _ => 0,
        };
        let before = inner.counted_bytes;
        inner.counted_bytes = now;
        self.0
            .resident_estimate
            .fetch_add(now as i64 - before as i64, Ordering::Relaxed);
    }
}

/// One directory row, or `None` when the entry was deleted between the
/// caller's snapshot/lookup and this lock.
///
/// The Hot arm recomputes [`ContextStats::of`] — an O(edges +
/// concepts) walk (dominated by `Context::top_concepts`'s degree
/// pass) — on every call rather than reading the cached `inner.stats`
/// [`Slot::Cold`] uses, and that recompute is not just an unclosed
/// optimization: `ContextStats::dead_ratio`'s own doc promises a hot
/// `context` (recomputed live) and a cold one (this cached snapshot)
/// never disagree, and `compact --dry-run`'s doc names the same
/// "live-for-hot, snapshot-for-cold" contract as what `GET /contexts`
/// serves — reading `inner.stats` for a Hot entry here would break
/// that promise the moment a write landed since the last flush. A
/// generation-stamped cache is the natural fix (`EntryInner` already
/// carries `graph_revision`), but this function holds only the entry's
/// READ lock, so it cannot memoize a fresh value back without either
/// interior mutability beside `stats` or upgrading to the write lock —
/// and upgrading would serialize `GET /contexts` against every graph
/// writer, the opposite of this lock's point. [`Context::top_concepts`]
/// and [`Context::label_sample`] each avoid the cheaper half of this
/// cost on their own (bounded selection, not a full sort; a bounded
/// take, not a full collect-then-truncate) without touching the
/// caching question at all.
fn describe_entry(name: String, entry: &Entry) -> Option<DirectoryEntry> {
    let inner = entry.inner.read();
    let (loaded, stats) = match &inner.slot {
        Slot::Hot(context) => (true, ContextStats::of(context)),
        Slot::Cold => (false, inner.stats.clone()),
        Slot::Deleted => return None,
    };
    Some(DirectoryEntry {
        id: entry.id.clone(),
        name,
        description: inner.meta.description.clone(),
        pinned: inner.meta.pinned,
        loaded,
        dice_floor: inner.meta.dice_floor,
        semantic_floor: inner.meta.semantic_floor,
        stats,
        usage: entry.usage.snapshot(),
        revision: entry.revision_snapshot(&inner),
        schema_mode: inner
            .schema
            .as_ref()
            .map(|schema| schema.document().mode.as_str().to_string()),
    })
}

/// How long a failed load's refusal is answered from memory before the
/// disk is tried again. Long enough that a client retry storm against
/// one broken `context` cannot grind the disk; short enough that
/// restoring the files heals the `context` without a restart.
pub(crate) const LOAD_FAILURE_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

/// Whether a remembered load failure (graph or passages) is still
/// within its quarantine window. Shared by `ensure_hot` and
/// `entry_passages` so the two can never drift on the boundary.
///
/// The `<` vs `<=` edge is not a gap a behavioral test can close: with
/// a real, unmocked clock, `elapsed()` at the call is always strictly
/// on one side of `LOAD_FAILURE_RETRY` or the other — hitting the
/// exact instant they're equal would take zero wall-clock time between
/// recording (or a test's `age_load_failures` aging) the failure and
/// checking it, which no code path here can produce.
#[mutants::skip]
fn still_quarantined(failed_at: &std::time::Instant) -> bool {
    failed_at.elapsed() < LOAD_FAILURE_RETRY
}

fn quarantined(load_failure: &Mutex<Option<std::time::Instant>>) -> bool {
    load_failure.lock().as_ref().is_some_and(still_quarantined)
}

fn vectors_unreadable(kind: &str, path: &Path) -> String {
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    format!(
        "the stored {kind} vectors ({file}) could not be loaded (retried at most every {}s); \
         if the file stays unreadable, restore it, or delete it to embed everything again",
        LOAD_FAILURE_RETRY.as_secs()
    )
}

/// How long a provider's most recently observed output width is
/// trusted for skipping a refresh's own width probe (issue #677 item
/// 2). Long enough that a busy, gloss-stable `context` stops paying a
/// provider round trip on every 5s flush tick; short enough that a
/// genuine backend swap is still caught well within a minute even for
/// a `context` whose own writes never trigger a real embed.
const WIDTH_OBSERVATION_TRUST: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether a remembered width observation is still within its trust
/// window. Same shape as `still_quarantined` above — the `<` boundary
/// is not a gap a behavioral test can close (see that function's doc)
/// — kept as its own predicate so both share the one place the
/// boundary is decided.
#[mutants::skip]
fn width_observation_fresh(observed_at: &std::time::Instant) -> bool {
    observed_at.elapsed() < WIDTH_OBSERVATION_TRUST
}

/// Loads the image behind a cold slot and replays whatever the WAL
/// holds above the image's watermark; hot slots pass through. On
/// success the slot is hot, the stats are fresh, and `wal_seq`
/// continues from the replay's tail. Every call lands in the cache
/// metrics: hot is a hit, a Cold→Hot attempt is a load — but a
/// quarantined refusal (below) is neither: no disk was touched.
///
/// A failed load is remembered: for the next [`LOAD_FAILURE_RETRY`]
/// this answers the same refusal without re-reading anything, so a
/// permanently corrupt `context` costs one read per interval instead of
/// one per request. The heal paths stay what they were — restore the
/// files and the next retry loads, or DELETE the `context`.
fn ensure_hot(
    data_dir: &Path,
    stem: &str,
    inner: &mut EntryInner,
    metrics: &Metrics,
    hydrator: Option<&crate::hydrate::Hydrator>,
) -> Result<(), String> {
    if matches!(inner.slot, Slot::Hot(_)) {
        metrics.record_cache_hit();
        return Ok(());
    }
    // Callers check the tombstone under this same lock before calling;
    // seeing one here means a caller forgot.
    if matches!(inner.slot, Slot::Deleted) {
        return Err(format!("context '{stem}' is deleted"));
    }
    if let Some((failed_at, refusal)) = &inner.load_failure
        && still_quarantined(failed_at)
    {
        return Err(format!(
            "{refusal} (quarantined after the failed load; the disk is retried at \
             most every {}s — restore the file family or DELETE the context)",
            LOAD_FAILURE_RETRY.as_secs()
        ));
    }
    // A lazy bucket boot materializes the family before its first
    // load; hydrated families return instantly. A family that cannot
    // be materialized cannot be loaded: same failure, same quarantine
    // (and the same retry cadence once the bucket recovers).
    if let Some(hydrator) = hydrator
        && let Err(error) = hydrator.ensure_context(stem)
    {
        let error = format!("context '{stem}' hydration failed: {error}");
        metrics.record_cache_load(false);
        inner.load_failure = Some((std::time::Instant::now(), error.clone()));
        return Err(error);
    }
    // ADR 0009 §5.2's boot-time consistency check, run here rather than
    // only at `scan_data_dir`: a hydrated (replica) family has no local
    // schema file until the line above lands it, so `scan_data_dir`'s
    // own pass (which runs before any hydration) cannot see it — this
    // is the one place both the plain-boot and the lazy-bucket path
    // are guaranteed to have the bytes locally before anything is
    // decided from them. Cheap and redundant on the plain path (that
    // one already passed the same check to get this far) but the only
    // check the replica path gets, so it always runs rather than only
    // when a hydrator is present.
    match schema::load_schema(data_dir, stem, inner.schema_digest.as_deref(), true) {
        Ok(schema) => inner.schema = schema.map(Arc::new),
        Err(error) => {
            let error = format!("context '{stem}': {error}");
            metrics.record_cache_load(false);
            inner.load_failure = Some((std::time::Instant::now(), error.clone()));
            return Err(error);
        }
    }
    let loaded = fs::read(image_path(data_dir, stem))
        .map_err(|e| format!("context '{stem}' image unreadable: {e}"))
        .and_then(|bytes| {
            Context::from_bytes(&bytes).map_err(|e| format!("context '{stem}' image corrupt: {e}"))
        })
        .and_then(|mut context| {
            // Replay runs whether or not the WAL is currently enabled:
            // a log left behind by an earlier run holds acknowledged
            // writes and must never be ignored. A corrupt log is the
            // image-corrupt severity, not a shrug — it holds writes
            // that exist nowhere else. Parsing and applying are one
            // `catch_unwind`-guarded unit (see `replay_wal_guarded`)
            // so a panic in either half quarantines the context
            // instead of crash-looping every subsequent access.
            let top = replay_wal_guarded(
                &wal_path(data_dir, stem),
                context.applied_seq(),
                &mut context,
            )
            .map_err(|e| format!("context '{stem}' WAL replay failed: {e}"))?;
            Ok((context, top))
        });
    let (mut context, top) = match loaded {
        Ok(loaded) => loaded,
        Err(error) => {
            metrics.record_cache_load(false);
            inner.load_failure = Some((std::time::Instant::now(), error.clone()));
            return Err(error);
        }
    };
    let nothing_was_replayed = top == context.applied_seq();
    let last_seq_in_the_log = nothing_was_replayed
        .then(|| fs::read(wal_path(data_dir, stem)).ok())
        .flatten()
        .and_then(|log| crate::ship::newest_seq(&log));
    metrics.record_cache_load(true);
    inner.load_failure = None;
    // The image carries knowledge only; tuning config lives in the
    // sidecar and is re-applied on every load.
    context.set_dice_floor(inner.meta.dice_floor);
    inner.stats = ContextStats::of(&context);
    inner.slot = Slot::Hot(Box::new(context));
    inner.wal_seq = top + 1;
    inner.loaded_log_tail = last_seq_in_the_log.map(|seq| LoadedLogTail {
        seq,
        wal_seq_at_load: top + 1,
    });
    // Floor, don't overwrite: after a crash the sidecar-seeded value
    // lags the WAL's tail and the replay top is the truth — but with
    // the WAL disabled (or a WAL-off history) the sidecar value is the
    // one that kept counting and the stale top must not regress it.
    inner.graph_revision = inner.graph_revision.max(top);
    // The image just read (plus its replayed log) is exactly what
    // memory now holds: nothing unpublished exists yet.
    inner.published_graph_revision = inner.graph_revision;
    // Re-stat rather than trust the registration-time size: appends
    // and truncations may have happened while this entry sat cold.
    inner.wal_bytes = fs::metadata(wal_path(data_dir, stem))
        .map(|meta| meta.len())
        .unwrap_or(0);
    Ok(())
}

/// The `Context` behind a slot known to be hot — either because
/// [`ensure_hot`] just returned `Ok` for it, or because the caller
/// itself just installed `Slot::Hot(...)` under the same lock it still
/// holds (`compact_context`'s rebuild, which never goes cold in
/// between). Panicking rather than returning an error is the point:
/// `ensure_hot` has exactly two `Ok` returns — the `matches!(inner.slot,
/// Slot::Hot(_))` fast path at its top, and falling off its end after
/// `inner.slot = Slot::Hot(...)` — and every caller holds the entry's
/// exclusive lock across both the slot becoming hot and this read, so
/// nothing else can demote the slot in between. A `Cold` or `Deleted`
/// slot here means that invariant has been broken inside this module
/// — a bug to surface loudly at the offending request, not a runtime
/// condition every call site would each have to handle. Every caller
/// that just made the slot hot reads the result through this pair (or
/// [`hot_context_mut`]) so they cannot drift on the wording or on
/// which lock they hold.
fn hot_context(inner: &EntryInner) -> &Context {
    let Slot::Hot(context) = &inner.slot else {
        unreachable!("ensure_hot leaves the slot hot");
    };
    context
}

/// [`hot_context`], mutably — same invariant, same justification.
fn hot_context_mut(inner: &mut EntryInner) -> &mut Context {
    let Slot::Hot(context) = &mut inner.slot else {
        unreachable!("ensure_hot leaves the slot hot");
    };
    context
}

#[cfg(test)]
mod tracing_code_tests {
    use super::*;

    #[test]
    fn passage_search_lanes_code_is_exhaustive_and_matches_adr_0008() {
        assert_eq!(PassageSearchLanes::NoQueryTerms.code(), "no_query_terms");
        assert_eq!(PassageSearchLanes::ZeroLimit.code(), "zero_limit");
        assert_eq!(
            PassageSearchLanes::Ran {
                vector: VectorLaneStatus::NoVectors
            }
            .code(),
            "ran"
        );
    }

    #[test]
    fn vector_lane_status_code_is_exhaustive_and_matches_adr_0008() {
        assert_eq!(
            VectorLaneStatus::Off {
                provider_configured: false
            }
            .code(),
            "off"
        );
        assert_eq!(
            VectorLaneStatus::QueryEmbeddingFailed("boom".to_string()).code(),
            "query_embedding_failed"
        );
        assert_eq!(VectorLaneStatus::NoVectors.code(), "no_vectors");
        assert_eq!(VectorLaneStatus::Unreadable.code(), "unreadable");
        assert_eq!(
            VectorLaneStatus::ModelChanged {
                stored: "a".to_string(),
                current: "b".to_string()
            }
            .code(),
            "model_changed"
        );
        assert_eq!(
            VectorLaneStatus::WidthChanged {
                stored: 384,
                current: 768
            }
            .code(),
            "width_changed"
        );
        assert_eq!(VectorLaneStatus::Ran { floor: 0.5 }.code(), "ran");
    }
}
