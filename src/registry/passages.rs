use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::atomic::Ordering;

use super::{AppState, ChangeKind, CitationLookup, Markers, QuotaGate};
use crate::passages::{AnnotateError, Annotation, AnnotationView};

// Test-only fault injection for `store_passages`'s quota-check-to-write
// window — the same shape as `storage::fail_persistence_ops_after`
// applied to a different boundary. A rigid two-party barrier at this
// exact point would deadlock whenever `Entry::passages_admission` is
// doing its job (it serializes entry to the boundary, so only one
// thread is ever there at once); a one-sided sleep instead widens the
// window on whichever thread reaches it, with no such requirement, so
// it costs nothing when a concurrent write is genuinely still blocked
// on the real lock.
#[cfg(test)]
thread_local! {
    static QUOTA_WRITE_CHECKPOINT_SLEEP: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

/// Arms [`hit_quota_write_checkpoint`] on the CALLING thread: its next
/// `store_passages` call sleeps for `duration` right after its quota
/// check passes, before it writes — impractical to construct the race
/// `Entry::passages_admission` guards against any other way, since a
/// `Barrier` wrapped around the whole call only synchronizes entry,
/// not this specific internal boundary.
#[cfg(test)]
pub(super) fn arm_quota_write_checkpoint_sleep(duration: std::time::Duration) {
    QUOTA_WRITE_CHECKPOINT_SLEEP.with(|cell| cell.set(Some(duration)));
}

#[cfg(test)]
fn hit_quota_write_checkpoint() {
    if let Some(duration) = QUOTA_WRITE_CHECKPOINT_SLEEP.with(std::cell::Cell::take) {
        std::thread::sleep(duration);
    }
}

#[cfg(not(test))]
#[mutants::skip] // dead under cfg(test) — mirrors context/consolidation.rs's injected_merge_evidence_loop_expiry
fn hit_quota_write_checkpoint() {}

#[cfg(test)]
thread_local! {
    static BEFORE_INDEX_FOLD_CHECKPOINT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn arm_before_index_fold_checkpoint(hook: impl FnOnce() + 'static) {
    BEFORE_INDEX_FOLD_CHECKPOINT.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
pub(super) fn hit_before_index_fold_checkpoint() {
    if let Some(hook) = BEFORE_INDEX_FOLD_CHECKPOINT.with(|cell| cell.borrow_mut().take()) {
        hook();
    }
}

#[cfg(not(test))]
#[mutants::skip] // dead under cfg(test) — mirrors hit_quota_write_checkpoint
pub(super) fn hit_before_index_fold_checkpoint() {}

pub(super) fn rekey_passage_searches(entry: &super::Entry) {
    entry.annotation_revision.fetch_add(1, Ordering::Relaxed);
}

/// Why a passage store was refused — the write path's two failure
/// families kept apart so a handler can answer 507 for the policy
/// refusal and 500 for the disk one, instead of flattening both into
/// one `io::Error`.
#[derive(Debug)]
pub enum PassagesWriteError {
    /// The store itself failed (load, append, fsync) — an operator
    /// problem, surfaced like every other io failure here.
    Io(io::Error),
    /// The `context` is at or over its declared storage ceiling
    /// (`TAGURU_CONTEXT_QUOTAS`) — the same 507 `storage_full`
    /// contract as the graph side's
    /// [`super::AccessError::QuotaExceeded`].
    QuotaExceeded(String),
}

impl AppState {
    /// Registers original text passages behind source ids, merge-upsert,
    /// persisted immediately. This is the server-side "storage of
    /// record" convenience the library deliberately does not have: the
    /// graph indexes knowledge and attributions carry opaque source ids;
    /// this store lets a client dereference those ids back to original
    /// wording — find with the graph, answer from the text. Passages are
    /// optional per source; nothing requires one to exist.
    pub fn store_passages(
        &self,
        id: &str,
        passages: BTreeMap<String, crate::passages::PassageSubmission>,
    ) -> Option<Result<crate::passages::StoreOutcome, PassagesWriteError>> {
        self.store_passages_under(id, passages, QuotaGate::Check)
    }

    /// [`Self::store_passages`] with the storage-quota gate chosen by
    /// the caller (see [`QuotaGate`]).
    pub(crate) fn store_passages_under(
        &self,
        id: &str,
        passages: BTreeMap<String, crate::passages::PassageSubmission>,
        gate: QuotaGate,
    ) -> Option<Result<crate::passages::StoreOutcome, PassagesWriteError>> {
        let entry = self.lookup_id(id)?;
        if gate == QuotaGate::Check {
            self.prepare_storage_quota_gate(&entry);
        }
        self.budgeted_entry_use(&entry, |entry| {
            let fence = entry.read_unless_deleted()?;
            // The storage-quota gate, before the store is even loaded: this
            // entrance only ever grows the context (retraction goes through
            // `retract_source`, which stays open at the ceiling), so no op
            // inspection is needed — the graph gate's `WalOp::grows` split
            // has no counterpart here. The admission lock is what makes
            // the gate real under the SHARED fence: without it, two
            // concurrent stores could read the same pre-write usage, both
            // pass, and only then serialize at the store's writer mutex —
            // already past the gate (see `Entry::passages_admission`).
            let admission = entry.passages_admission.lock();
            if gate == QuotaGate::Check
                && let Some((used, ceiling)) = self.storage_quota_excess(&fence, entry)
            {
                self.0.metrics.record_storage_quota_refusal();
                return Some(Err(PassagesWriteError::QuotaExceeded(
                    super::storage_quota_message(&fence.name, &entry.id, used, ceiling),
                )));
            }
            hit_quota_write_checkpoint();
            let outcome = match self.entry_passages(entry, &entry.id) {
                Ok(store) => {
                    let sources: Vec<String> = passages.keys().cloned().collect();
                    let stored = self
                        .record_unshipped_write()
                        .and_then(|()| store.store(passages));
                    // The append is settled (durable or refused) and its
                    // bytes are on the store's books — the next admission
                    // reads them; the index folding below needs no gate.
                    drop(admission);
                    if stored.is_ok() {
                        hit_before_index_fold_checkpoint();
                        // Every store lock is released again; fold the new
                        // paragraphs into the resident index.
                        self.refresh_bm25(entry, &store, &sources);
                        entry.passages_embed_dirty.store(true, Ordering::Relaxed);
                        rekey_passage_searches(entry);
                        // Bump AFTER the batch applied (a reader observing
                        // the new value sees the new passages); fetch_max
                        // because concurrent batches finish out of order.
                        entry
                            .passage_revision
                            .fetch_max(store.watermark(), Ordering::Relaxed);
                        // The change feed's passage-side entrance (#422):
                        // one event per source, the unit a syncing client
                        // re-pulls. Under the shared fence like the store
                        // itself; the ring's own mutex orders concurrent
                        // batches.
                        entry.changes.lock().extend(sources.iter().map(|source| {
                            crate::registry::ChangeKind::SourceStored {
                                source_id: source.clone(),
                            }
                        }));
                    }
                    stored.map_err(PassagesWriteError::Io)
                }
                // The load failed before any write; the admission falls
                // with the enclosing scope.
                Err(error) => Err(PassagesWriteError::Io(error)),
            };
            drop(fence);
            Some(outcome)
        })
    }

    /// The window→eligible-source join of a windowed graph read
    /// (ADR 0011 §4 steps 1–2): every source name whose metadata the
    /// filter admits, read from the passage store — the one place
    /// `SourceMeta` lives — for a handler to resolve into a
    /// [`taguru::context::SourceWindow`] inside its `read_context`
    /// closure. Runs BEFORE `read_context`, like `hidden_label`: the
    /// store takes its own locks, and this keeps the join out of the
    /// entry's read path. `None` when the `context` does not exist.
    /// Sources with no stored passage (associations-only imports) have
    /// no metadata and are absent by construction — ADR 0011 §4's
    /// documented rule for undatable sources, not an oversight.
    pub fn window_source_names(
        &self,
        id: &str,
        filter: &crate::passages::SourceFilter,
    ) -> Option<io::Result<std::collections::BTreeSet<String>>> {
        self.budgeted_cache_use(id, |entry| {
            let _fence = entry.read_unless_deleted()?;
            Some(
                self.entry_passages(entry, &entry.id)
                    .map(|store| store.eligible_sources(filter).0),
            )
        })
    }

    /// Every source's effective time (`date.or(stored_at)`, the
    /// `SourceFilter` rule) as one map — the consolidation audit's
    /// join input (ADR 0012 §4 `staleness`, the ADR 0011 §4 layering:
    /// dates never enter the library, so the caller joins by name).
    /// Sources with neither field — and sources with no stored passage
    /// at all — are simply absent. `None` when the `context` does not
    /// exist. Runs before `read_context`, like `window_source_names`.
    pub fn source_effective_times(
        &self,
        id: &str,
    ) -> Option<io::Result<std::collections::HashMap<String, u64>>> {
        self.budgeted_cache_use(id, |entry| {
            let _fence = entry.read_unless_deleted()?;
            Some(self.entry_passages(entry, &entry.id).map(|store| {
                store
                    .source_entries()
                    .into_iter()
                    .filter_map(|(source, meta)| {
                        meta.date.or(meta.stored_at).map(|time| (source, time))
                    })
                    .collect()
            }))
        })
    }

    /// Dereferences source ids (as found on attributions) back to their
    /// registered passages, reporting the ids that have none.
    #[allow(clippy::type_complexity)]
    pub fn lookup_passages(
        &self,
        id: &str,
        sources: &[String],
    ) -> Option<io::Result<FoundPassages>> {
        self.budgeted_cache_use(id, |entry| {
            let _fence = entry.read_unless_deleted()?;
            let store = match self.entry_passages(entry, &entry.id) {
                Ok(store) => store,
                Err(error) => return Some(Err(error)),
            };
            let mut passages = BTreeMap::new();
            let mut missing = Vec::new();
            let mut annotations = BTreeMap::new();
            for source in sources {
                match store.get(source) {
                    Some(record) => {
                        passages.insert(source.clone(), record.text.to_string());
                        let on_source = store.annotations_on(source, None, &record);
                        if !on_source.is_empty() {
                            annotations.insert(source.clone(), on_source);
                        }
                    }
                    None => missing.push(source.clone()),
                }
            }
            Some(Ok((passages, missing, annotations)))
        })
    }

    /// Resolves one `(source, paragraph index)` pair to its verbatim
    /// excerpt — the located counterpart of `lookup_passages`'
    /// whole-document dereference. Reuses `PassageRecord::paragraph`,
    /// the same slice `search_passages` goes through for its hits, so
    /// the two can never disagree about what a paragraph's text is.
    /// The section label and locator (ADR 0007 §7) come from the same
    /// resident record via `section_for`/`locator_for`, each `None`
    /// when the index falls outside what the source's import stored.
    pub fn citation(
        &self,
        id: &str,
        source: &str,
        index: u32,
    ) -> Option<io::Result<CitationLookup>> {
        self.budgeted_cache_use(id, |entry| {
            let _fence = entry.read_unless_deleted()?;
            let store = match self.entry_passages(entry, &entry.id) {
                Ok(store) => store,
                Err(error) => return Some(Err(error)),
            };
            let Some(record) = store.get(source) else {
                return Some(Ok(CitationLookup::UnknownSource));
            };
            let Some((_, text)) = record.paragraph(index as usize) else {
                return Some(Ok(CitationLookup::IndexOutOfRange));
            };
            let section = record.section_for(index as usize).map(str::to_string);
            let locator = record.locator_for(index as usize).cloned();
            let annotations = store.annotations_on(source, Some(index), &record);
            Some(Ok(CitationLookup::Found {
                text: text.to_string(),
                section,
                locator,
                annotations,
            }))
        })
    }

    /// Resolves `(source, paragraph)` locator keys — as found on
    /// attributions — to the section label and typed citation locator
    /// (ADR 0007 §7) governing each, batching every pair an
    /// association-bearing response needs into one passage-store load
    /// rather than one per attribution. Best-effort: an unknown
    /// `context`, a deleted entry, or a passage-store load failure all
    /// resolve to an empty map rather than an error. Association reads
    /// (recall, query, explore, activate, unreachable_from) are graph
    /// reads first; these markers are enrichment on top, not a hard
    /// dependency the way `citation`'s text lookup is. A pair with no
    /// covering marker simply carries `None` in [`Markers`] — the same
    /// null-means-nothing contract `Attribution::paragraph` already
    /// makes, never a fabricated value. An empty `keys` iterator skips
    /// the passage-store load entirely, so a graph-only response (no
    /// attribution carries a paragraph) never touches passages.
    ///
    /// Not to be confused with `(source, paragraph)` "locator" keys
    /// themselves (`keys`' own element type, also `api::locator_keys`'
    /// output) — this resolves each key to the typed citation
    /// [`crate::passages::Locator`] payload, a different sense of the
    /// word.
    pub fn resolve_markers(
        &self,
        id: &str,
        keys: impl Iterator<Item = (String, u32)>,
    ) -> HashMap<(String, u32), Markers> {
        let mut keys = keys.peekable();
        if keys.peek().is_none() {
            return HashMap::new();
        }
        self.budgeted_cache_use(id, |entry| {
            let _fence = entry.read_unless_deleted()?;
            let store = self
                .entry_passages(entry, &entry.id)
                .inspect_err(|error| {
                    tracing::warn!(
                        context = %id,
                        %error,
                        "marker resolution: passage store load failed; continuing without \
                         section/locator labels"
                    );
                })
                .ok()?;
            Some(
                keys.filter_map(|(source, paragraph)| {
                    let record = store.get(&source)?;
                    let section = record.section_for(paragraph as usize).map(str::to_string);
                    let locator = record.locator_for(paragraph as usize).cloned();
                    if section.is_none() && locator.is_none() {
                        return None;
                    }
                    Some(((source, paragraph), Markers { section, locator }))
                })
                .collect(),
            )
        })
        .unwrap_or_default()
    }

    /// The source ids that currently have a registered passage.
    pub fn passage_sources(&self, id: &str) -> Option<io::Result<Vec<String>>> {
        self.budgeted_cache_use(id, |entry| {
            let _fence = entry.read_unless_deleted()?;
            Some(
                self.entry_passages(entry, &entry.id)
                    .map(|store| store.source_ids()),
            )
        })
    }

    /// [`Self::passage_sources`] with each source's metadata (#167)
    /// beside it — what `list_sources` renders its `entries` from.
    #[allow(clippy::type_complexity)]
    pub fn passage_source_entries(
        &self,
        id: &str,
    ) -> Option<io::Result<Vec<(String, crate::passages::SourceMeta)>>> {
        self.budgeted_cache_use(id, |entry| {
            let _fence = entry.read_unless_deleted()?;
            Some(
                self.entry_passages(entry, &entry.id)
                    .map(|store| store.source_entries()),
            )
        })
    }

    /// Writes a reader's annotation on `source` (or one of its
    /// paragraphs) — a growth write, so it passes the same admission
    /// lock and storage-quota gate as [`Self::store_passages`].
    pub fn annotate(
        &self,
        id: &str,
        source: &str,
        paragraph: Option<u32>,
        body: String,
        author: Option<String>,
    ) -> Option<Result<Annotation, AnnotationWriteError>> {
        let entry = self.lookup_id(id)?;
        self.prepare_storage_quota_gate(&entry);
        self.budgeted_entry_use(&entry, |entry| {
            let fence = entry.read_unless_deleted()?;
            let admission = entry.passages_admission.lock();
            if let Some((used, ceiling)) = self.storage_quota_excess(&fence, entry) {
                self.0.metrics.record_storage_quota_refusal();
                return Some(Err(AnnotationWriteError::QuotaExceeded(
                    super::storage_quota_message(&fence.name, &entry.id, used, ceiling),
                )));
            }
            let outcome = match self.entry_passages(entry, &entry.id) {
                Ok(store) => {
                    let written = self
                        .record_unshipped_write()
                        .map_err(AnnotateError::Io)
                        .and_then(|()| {
                            store.annotate(source, paragraph, body, author, mint_annotation_id())
                        })
                        .map_err(AnnotationWriteError::Annotate);
                    drop(admission);
                    if written.is_ok() {
                        entry.annotation_revision.fetch_add(1, Ordering::Relaxed);
                        entry.changes.lock().push(ChangeKind::AnnotationsChanged {
                            source_id: source.to_string(),
                        });
                    }
                    written
                }
                Err(error) => Err(AnnotationWriteError::Annotate(AnnotateError::Io(error))),
            };
            drop(fence);
            Some(outcome)
        })
    }

    /// `source`'s annotations, in write order.
    pub fn annotations(&self, id: &str, source: &str) -> Option<io::Result<Vec<AnnotationView>>> {
        self.budgeted_cache_use(id, |entry| {
            let _fence = entry.read_unless_deleted()?;
            Some(
                self.entry_passages(entry, &entry.id)
                    .map(|store| store.annotations(Some(source))),
            )
        })
    }

    /// Adds the annotations an import stream brings for `source` (an
    /// export being restored, or a promotion), skipping every id the
    /// `context` already holds, and returns how many it added (#1208).
    /// Not quota-gated: the write is part of a batch the destination's
    /// gates already admitted, and a refusal here would leave that batch
    /// half-applied.
    pub fn restore_annotations(
        &self,
        id: &str,
        source: &str,
        annotations: &[Annotation],
    ) -> io::Result<usize> {
        if annotations.is_empty() {
            return Ok(0);
        }
        self.budgeted_cache_use(id, |entry| {
            let _fence = entry.read_unless_deleted()?;
            let added = self.entry_passages(entry, &entry.id).and_then(|store| {
                self.record_unshipped_write()?;
                store.merge_annotations(source, annotations)
            });
            if let Ok(1..) = added {
                entry.annotation_revision.fetch_add(1, Ordering::Relaxed);
                entry.changes.lock().push(ChangeKind::AnnotationsChanged {
                    source_id: source.to_string(),
                });
            }
            Some(added)
        })
        .unwrap_or(Ok(0))
    }

    /// How many of `ids` the `context` holds on no source — what
    /// [`Self::restore_annotations`] would add, for a dry run, counting
    /// the annotations on `emptied` sources as gone; `None` when the
    /// `context` does not exist (yet).
    pub fn unheld_annotation_ids<'a>(
        &self,
        id: &str,
        ids: impl Iterator<Item = &'a str>,
        emptied: Option<&BTreeSet<String>>,
    ) -> Option<io::Result<usize>> {
        self.budgeted_cache_use(id, |entry| {
            let _fence = entry.read_unless_deleted()?;
            Some(
                self.entry_passages(entry, &entry.id)
                    .map(|store| store.unheld_annotation_ids(ids, emptied)),
            )
        })
    }

    /// Deletes one annotation by id; `Ok(None)` when the `context` has
    /// no annotation with that id.
    pub fn delete_annotation(
        &self,
        id: &str,
        annotation_id: &str,
    ) -> Option<io::Result<Option<String>>> {
        self.budgeted_cache_use(id, |entry| {
            let _fence = entry.read_unless_deleted()?;
            let store = match self.entry_passages(entry, &entry.id) {
                Ok(store) => store,
                Err(error) => return Some(Err(error)),
            };
            let deleted = self
                .record_unshipped_write()
                .and_then(|()| store.unannotate(annotation_id));
            if let Ok(Some(source)) = &deleted {
                entry.annotation_revision.fetch_add(1, Ordering::Relaxed);
                entry.changes.lock().push(ChangeKind::AnnotationsChanged {
                    source_id: source.clone(),
                });
            }
            Some(deleted)
        })
    }
}

pub type FoundPassages = (
    BTreeMap<String, String>,
    Vec<String>,
    BTreeMap<String, Vec<AnnotationView>>,
);

/// Why an annotation write was refused: the store's own refusal, or
/// the `context`'s storage quota — kept apart for the same 507-versus-
/// 4xx/500 split as [`PassagesWriteError`].
#[derive(Debug)]
pub enum AnnotationWriteError {
    Annotate(AnnotateError),
    QuotaExceeded(String),
}

/// Mints an annotation id: a UUID v4, with the same
/// `TAGURU_TEST_DETERMINISTIC_IDS` hook as `mint_context_id` on a
/// counter of its own (variant nibble `a`), so minting annotations
/// never shifts the context ids committed wire fixtures carry.
fn mint_annotation_id() -> String {
    if std::env::var_os("TAGURU_TEST_DETERMINISTIC_IDS").is_some() {
        use std::sync::atomic::AtomicU64;
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        return format!("00000000-0000-4000-a000-{n:012x}");
    }
    uuid::Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use super::*;
    use crate::registry::ContextMeta;
    use crate::registry::LOAD_FAILURE_RETRY;
    use crate::registry::paths::{passages_path, passages_wal_path, sources_path};
    use crate::registry::test_support::{plain, scratch_dir, stem_on_disk, test_id};
    use crate::registry::{BootOptions, ContextQuota};

    #[test]
    fn passages_store_lookup_and_survive_restart() {
        let dir = scratch_dir("passages");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            let mut passages = BTreeMap::new();
            passages.insert(
                "第1段落".to_string(),
                "青嶺酒造は、雲居県霧沢町にある日本酒の蔵元である。".to_string(),
            );
            assert_eq!(
                state
                    .store_passages(&state.id_of("sake"), plain(passages))
                    .unwrap()
                    .unwrap()
                    .stored,
                1
            );
        }

        // A fresh boot serves the registered passage; unknown sources
        // come back as missing rather than erroring.
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let (passages, missing, _) = state
            .lookup_passages(
                &state.id_of("sake"),
                &["第1段落".to_string(), "第9段落".to_string()],
            )
            .unwrap()
            .unwrap();
        assert!(passages["第1段落"].starts_with("青嶺酒造は"));
        assert_eq!(missing, vec!["第9段落".to_string()]);
        assert_eq!(
            state
                .passage_sources(&state.id_of("sake"))
                .unwrap()
                .unwrap(),
            vec!["第1段落"]
        );
        assert!(state.lookup_passages(&state.id_of("nope"), &[]).is_none());

        // Deleting the context removes the whole passage file family:
        // the log the store just wrote, any snapshot, and a legacy
        // sources file left over from before the migration.
        let stem = state.stem_of("sake").unwrap();
        fs::write(sources_path(&dir, &stem), br#"{"legacy":"remnant"}"#).unwrap();
        state.delete(&state.id_of("sake")).unwrap().unwrap();
        assert!(!sources_path(&dir, &stem).exists());
        assert!(!passages_path(&dir, &stem).exists());
        assert!(!passages_wal_path(&dir, &stem).exists());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_passage_write_racing_a_delete_backs_off_at_the_tombstone() {
        let dir = scratch_dir("passage-delete-race");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("第1段落".to_string(), "本文。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages.clone()))
            .unwrap()
            .unwrap();

        // The racing writer's handle predates the delete — exactly the
        // window the read fence exists for.
        let entry = state.lookup_named("sake").unwrap();
        let stem = entry.id.clone();
        state.delete(&state.id_of("sake")).unwrap().unwrap();
        assert!(
            entry.read_unless_deleted().is_none(),
            "a handle from before the delete must see the tombstone"
        );
        assert!(
            state
                .store_passages(&state.id_of("sake"), plain(passages))
                .is_none(),
            "the name is gone; nothing may recreate it"
        );
        assert!(
            !passages_wal_path(&dir, &stem).exists(),
            "no passage file rose from the dead"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The passage store gets the same quarantine as the graph image:
    /// a broken snapshot or log answers its remembered refusal instead
    /// of being re-read on every passage request.
    #[test]
    fn a_failed_passage_load_is_quarantined_like_the_image() {
        let dir = scratch_dir("passage-quarantine");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .store_passages(
                    &state.id_of("sake"),
                    BTreeMap::from([(
                        "a.md".to_string(),
                        crate::passages::PassageSubmission::plain("本文。"),
                    )]),
                )
                .unwrap()
                .unwrap();
            state.flush_dirty();
        }
        let log = passages_wal_path(&dir, &stem_on_disk(&dir, "sake"));
        let healthy = fs::read(&log).unwrap();
        let mut corrupt = healthy.clone();
        corrupt.splice(0..0, *b"not json\n"); // a corrupt INTERIOR line
        fs::write(&log, &corrupt).unwrap();

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let sources = ["a.md".to_string()];
        let first = state
            .lookup_passages(&state.id_of("sake"), &sources)
            .expect("registered")
            .unwrap_err();
        assert!(!first.to_string().contains("quarantined"), "{first}");

        fs::write(&log, &healthy).unwrap();
        let second = state
            .lookup_passages(&state.id_of("sake"), &sources)
            .expect("registered")
            .unwrap_err();
        assert!(second.to_string().contains("quarantined"), "{second}");

        state.age_load_failures("sake", LOAD_FAILURE_RETRY);
        let (passages, missing, _) = state
            .lookup_passages(&state.id_of("sake"), &sources)
            .expect("registered")
            .unwrap();
        assert!(missing.is_empty());
        assert_eq!(passages["a.md"], "本文。");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn eviction_drops_resident_passages_and_a_later_lookup_still_answers() {
        let dir = scratch_dir("passage-evict");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "第1段落".to_string(),
            "仕込み水は雲居山の伏流水。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("sake").unwrap();
        assert!(state.evict_entry("sake", &entry));
        assert!(
            entry.passages.lock().is_none(),
            "eviction must drop the resident passage store"
        );
        // Durability never depended on residency: the next access
        // reloads from the log (or the snapshot the eviction wrote).
        let (found, missing, _) = state
            .lookup_passages(&state.id_of("sake"), &["第1段落".to_string()])
            .unwrap()
            .unwrap();
        assert!(found["第1段落"].starts_with("仕込み水"));
        assert!(missing.is_empty());

        let _ = fs::remove_dir_all(dir);
    }

    /// ADR 0011 §4 steps 1–2 at the registry seam: the passage store's
    /// metadata decides which sources a window admits, and that set —
    /// resolved into a `SourceWindow` inside `read_context` — is what a
    /// windowed graph read sees. A source with no stored passage has no
    /// metadata and is invisible to every window, by the documented
    /// rule.
    #[test]
    fn window_source_names_joins_metadata_and_feeds_windowed_reads() {
        use crate::passages::{PassageSubmission, SourceFilter, SourceMeta};
        use taguru::deadline::Deadline;

        let dir = scratch_dir("window-join");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        let dated = |text: &str, date: u64| PassageSubmission {
            meta: SourceMeta {
                date: Some(date),
                ..SourceMeta::default()
            },
            ..PassageSubmission::plain(text.to_string())
        };
        let mut passages = BTreeMap::new();
        passages.insert("doc-old".to_string(), dated("旧杜氏は高瀬。", 100));
        passages.insert("doc-new".to_string(), dated("新杜氏は青山。", 200));
        state
            .store_passages(&state.id_of("sake"), passages)
            .unwrap()
            .unwrap();

        let assert_op = |object: &str, source: &str| crate::registry::AssocOp {
            subject: "蔵".to_string(),
            label: "杜氏".to_string(),
            object: object.to_string(),
            weight: 1.0,
            source: Some(source.to_string()),
            paragraph: None,
        };
        state
            .add_associations(
                &state.id_of("sake"),
                vec![
                    assert_op("高瀬", "doc-old"),
                    assert_op("青山", "doc-new"),
                    // An associations-only source: no passage, no
                    // metadata, invisible to every window.
                    assert_op("幽霊", "doc-undated"),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let window_after = SourceFilter {
            tags: Vec::new(),
            since: Some(150),
            until: None,
        };
        let eligible = state
            .window_source_names(&state.id_of("sake"), &window_after)
            .unwrap()
            .unwrap();
        assert_eq!(
            eligible.iter().collect::<Vec<_>>(),
            vec!["doc-new"],
            "the join admits exactly the in-window, dated sources"
        );

        let hits = state
            .read_context(&state.id_of("sake"), |context| {
                let window = context.source_window(eligible.iter().map(String::as_str));
                context.query_any_within(&["蔵"], &[], &[], &window)
            })
            .unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].object, "青山");

        // The unwindowed read still sees all three, undated included.
        let all = state
            .read_context(&state.id_of("sake"), |context| {
                context.query_any(&["蔵"], &[], &[])
            })
            .unwrap();
        assert_eq!(all.len(), 3);

        assert!(
            state
                .window_source_names(&state.id_of("nope"), &window_after)
                .is_none(),
            "an unknown context is None, matching lookup_passages"
        );

        // The upper bound AT the boundary: [since, until) is half-open,
        // so until == doc-new's own date (200) excludes it — the
        // operator-confusion (< vs <=) this value is the only witness
        // for at this layer.
        let window_before = SourceFilter {
            tags: Vec::new(),
            since: None,
            until: Some(200),
        };
        let eligible = state
            .window_source_names(&state.id_of("sake"), &window_before)
            .unwrap()
            .unwrap();
        assert_eq!(eligible.iter().collect::<Vec<_>>(), vec!["doc-old"]);

        // source_effective_times, the consolidation audit's join input:
        // dated sources map to their date, the undated
        // associations-only source is absent, an unknown context is
        // None.
        let times = state
            .source_effective_times(&state.id_of("sake"))
            .unwrap()
            .unwrap();
        assert_eq!(times.get("doc-old"), Some(&100));
        assert_eq!(times.get("doc-new"), Some(&200));
        assert!(!times.contains_key("doc-undated"));
        assert!(state.source_effective_times(&state.id_of("nope")).is_none());

        let _ = fs::remove_dir_all(dir);
    }

    /// #678: `store_passages`'s own comment explains why the
    /// `passages_admission` lock is load-bearing — without it, two
    /// concurrent writes could both read the same pre-write usage and
    /// both pass a ceiling only one of them should cross. A one-byte
    /// ceiling (any real write crosses it) makes the outcome
    /// deterministic under a genuine race: exactly one of two
    /// concurrent first-writes must land, whichever wins the lock, and
    /// the other must see the ceiling already crossed.
    ///
    /// A bare `Barrier` around the whole call only synchronizes entry
    /// into `store_passages`, not the quota-check-to-write window
    /// itself — with the real lock present, the two threads still
    /// serialize a few instructions later, so a mutant that deleted
    /// the lock could easily go uncaught (CodeRabbit review, PR #685).
    /// `arm_quota_write_checkpoint_sleep` widens that exact window
    /// deterministically: with the lock, the second thread cannot even
    /// reach the checkpoint until the first has finished (checked,
    /// slept, written, unlocked), so the sleep changes nothing; without
    /// it, both threads pass the quota check, both then sleep, and
    /// both write — turning "the lock is gone" into a reliably
    /// observable `(2, 0)` instead of the same `(1, 1)` either way.
    #[test]
    fn concurrent_store_passages_calls_serialize_at_the_quota_gate() {
        use std::thread;
        use std::time::Duration;

        let dir = scratch_dir("passages-admission-quota");
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                context_quotas: HashMap::from([(
                    test_id("sake"),
                    ContextQuota {
                        storage_bytes: Some(1),
                        cache_bytes: None,
                    },
                )]),
                ..BootOptions::default()
            },
        )
        .unwrap();
        state
            .create_if_absent(&test_id("sake"), "sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        let state = Arc::new(state);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|i| {
                let state = Arc::clone(&state);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    arm_quota_write_checkpoint_sleep(Duration::from_millis(200));
                    state.store_passages(
                        &state.id_of("sake"),
                        BTreeMap::from([(
                            format!("race-{i}.md"),
                            crate::passages::PassageSubmission::plain("本文。"),
                        )]),
                    )
                })
            })
            .collect();
        let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        let successes = outcomes
            .iter()
            .filter(|outcome| matches!(outcome, Some(Ok(_))))
            .count();
        let refusals = outcomes
            .iter()
            .filter(|outcome| matches!(outcome, Some(Err(PassagesWriteError::QuotaExceeded(_)))))
            .count();
        assert_eq!(
            (successes, refusals),
            (1, 1),
            "the admission lock must serialize the race so exactly one of two \
             concurrent first-writes past a one-byte ceiling lands: {outcomes:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// #678: `citation`'s three ordinary answers — a resolvable
    /// index (with and without markers), an unknown source, and an
    /// index past the source's stored range — had no dedicated
    /// coverage; only its HTTP-layer callers were exercised.
    #[test]
    fn citation_reports_found_unknown_source_and_out_of_range_index() {
        let dir = scratch_dir("citation");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // `section_for` walks back to the nearest marker at or before
        // `index` (a heading applies to every paragraph until the
        // next one); `locator_for` is an exact match only, never
        // extending to the next paragraph. The marker placement below
        // (section on paragraph 1, locator on paragraph 0) exercises
        // both semantics distinctly.
        state
            .store_passages(
                &state.id_of("sake"),
                BTreeMap::from([(
                    "doc".to_string(),
                    crate::passages::PassageSubmission {
                        text: "第1段落。\n\n第2段落。".to_string(),
                        questions: Vec::new(),
                        sections: vec![(1, "はじめに".to_string())],
                        locators: vec![(
                            0,
                            crate::passages::Locator {
                                kind: "page".to_string(),
                                value: "1".to_string(),
                            },
                        )],
                        meta: crate::passages::SourceMeta::default(),
                    },
                )]),
            )
            .unwrap()
            .unwrap();

        let Some(Ok(CitationLookup::Found {
            text,
            section,
            locator,
            ..
        })) = state.citation(&state.id_of("sake"), "doc", 0)
        else {
            panic!("index 0 must resolve");
        };
        assert_eq!(text, "第1段落。");
        assert!(section.is_none(), "before the first section marker");
        assert_eq!(
            locator,
            Some(crate::passages::Locator {
                kind: "page".to_string(),
                value: "1".to_string(),
            })
        );

        let Some(Ok(CitationLookup::Found {
            text,
            section,
            locator,
            ..
        })) = state.citation(&state.id_of("sake"), "doc", 1)
        else {
            panic!("index 1 must resolve");
        };
        assert_eq!(text, "第2段落。");
        assert_eq!(section.as_deref(), Some("はじめに"));
        assert!(
            locator.is_none(),
            "a locator does not extend past its own paragraph"
        );

        assert!(matches!(
            state.citation(&state.id_of("sake"), "nope", 0),
            Some(Ok(CitationLookup::UnknownSource))
        ));
        assert!(matches!(
            state.citation(&state.id_of("sake"), "doc", 99),
            Some(Ok(CitationLookup::IndexOutOfRange))
        ));
        assert!(
            state.citation(&state.id_of("nazo"), "doc", 0).is_none(),
            "an unknown context is the outer None"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// #678: `citation`'s load-failure arm — same corrupt-log
    /// technique as `a_failed_passage_load_is_quarantined_like_the_image`.
    #[test]
    fn citation_reports_a_load_failure_as_err() {
        let dir = scratch_dir("citation-load-failure");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .store_passages(
                    &state.id_of("sake"),
                    plain(BTreeMap::from([("doc".to_string(), "本文。".to_string())])),
                )
                .unwrap()
                .unwrap();
            state.flush_dirty();
        }
        let log = passages_wal_path(&dir, &stem_on_disk(&dir, "sake"));
        let mut corrupt = fs::read(&log).unwrap();
        corrupt.splice(0..0, *b"not json\n");
        fs::write(&log, &corrupt).unwrap();

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert!(matches!(
            state.citation(&state.id_of("sake"), "doc", 0),
            Some(Err(_))
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    /// #678: `resolve_markers`'s best-effort degrades — an empty key
    /// iterator skips the store load entirely (the "graph-only
    /// response never touches passages" contract), an unknown `context`
    /// degrades to an empty map — and the null-means-nothing contract:
    /// a key with no covering marker simply never lands in the result,
    /// it is not fabricated as `Markers::default()`.
    #[test]
    fn resolve_markers_only_maps_keys_that_actually_carry_a_marker() {
        let dir = scratch_dir("resolve-markers");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        // Checked before AND after: an empty result alone cannot tell
        // "skipped the load" apart from "loaded an empty/failed store
        // and got nothing back" — the store's own residency is the
        // only witness that the short-circuit itself fired.
        let entry = state.lookup_named("sake").unwrap();
        assert!(
            entry.passages.lock().is_none(),
            "nothing has touched the store yet"
        );
        assert!(
            state
                .resolve_markers(&state.id_of("sake"), std::iter::empty())
                .is_empty(),
            "an empty key iterator must skip the store load entirely"
        );
        assert!(
            entry.passages.lock().is_none(),
            "an empty key iterator must never have loaded the store"
        );
        assert!(
            state
                .resolve_markers(
                    &state.id_of("no-such-context"),
                    std::iter::once(("doc".to_string(), 0u32))
                )
                .is_empty(),
            "a non-empty iterator against an unknown context degrades to empty"
        );

        // `section_for` walks back to the nearest preceding marker, so
        // both markers sit on paragraph 1 (not 0): paragraph 0 then
        // has genuinely no marker of either kind, the case this test
        // needs to prove is dropped, not fabricated as an empty
        // `Markers`. Combining section and locator on the same
        // paragraph exercises `locator` actually resolving to
        // `Some(_)` — the prior version of this test only ever
        // asserted it `None`.
        state
            .store_passages(
                &state.id_of("sake"),
                BTreeMap::from([(
                    "doc".to_string(),
                    crate::passages::PassageSubmission {
                        text: "第1段落。\n\n第2段落。".to_string(),
                        questions: Vec::new(),
                        sections: vec![(1, "はじめに".to_string())],
                        locators: vec![(
                            1,
                            crate::passages::Locator {
                                kind: "page".to_string(),
                                value: "1".to_string(),
                            },
                        )],
                        meta: crate::passages::SourceMeta::default(),
                    },
                )]),
            )
            .unwrap()
            .unwrap();

        let keys = vec![
            ("doc".to_string(), 1u32),  // carries both markers
            ("doc".to_string(), 0u32),  // no marker at all
            ("nope".to_string(), 0u32), // unknown source
        ];
        let resolved = state.resolve_markers(&state.id_of("sake"), keys.into_iter());
        assert_eq!(
            resolved.len(),
            1,
            "only the keyed marker survives: {resolved:?}"
        );
        let markers = &resolved[&("doc".to_string(), 1)];
        assert_eq!(markers.section.as_deref(), Some("はじめに"));
        assert_eq!(
            markers.locator,
            Some(crate::passages::Locator {
                kind: "page".to_string(),
                value: "1".to_string(),
            })
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// #678: `resolve_markers`'s load-failure degrade — an empty map,
    /// not an error, since the markers it resolves are enrichment on
    /// top of an association read, never a hard dependency.
    #[test]
    fn resolve_markers_degrades_to_an_empty_map_on_a_load_failure() {
        let dir = scratch_dir("resolve-markers-load-failure");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .store_passages(
                    &state.id_of("sake"),
                    plain(BTreeMap::from([("doc".to_string(), "本文。".to_string())])),
                )
                .unwrap()
                .unwrap();
            state.flush_dirty();
        }
        let log = passages_wal_path(&dir, &stem_on_disk(&dir, "sake"));
        let mut corrupt = fs::read(&log).unwrap();
        corrupt.splice(0..0, *b"not json\n");
        fs::write(&log, &corrupt).unwrap();

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert!(
            state
                .resolve_markers(
                    &state.id_of("sake"),
                    std::iter::once(("doc".to_string(), 0u32))
                )
                .is_empty()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// #678: `passage_source_entries` — `passage_sources` with each
    /// source's metadata beside it, what `list_sources` renders its
    /// `entries` from. Had no dedicated coverage of its own.
    #[test]
    fn passage_source_entries_pairs_ids_with_their_metadata() {
        let dir = scratch_dir("passage-source-entries");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // Two sources with distinct date/tags: a single source cannot
        // catch a zipped-in-the-wrong-order id/metadata mismatch.
        state
            .store_passages(
                &state.id_of("sake"),
                BTreeMap::from([
                    (
                        "doc-a".to_string(),
                        crate::passages::PassageSubmission {
                            text: "文書A。".to_string(),
                            questions: Vec::new(),
                            sections: Vec::new(),
                            locators: Vec::new(),
                            meta: crate::passages::SourceMeta {
                                stored_at: None,
                                date: Some(1_700_000_000),
                                tags: vec!["tag-a".to_string()],
                            },
                        },
                    ),
                    (
                        "doc-b".to_string(),
                        crate::passages::PassageSubmission {
                            text: "文書B。".to_string(),
                            questions: Vec::new(),
                            sections: Vec::new(),
                            locators: Vec::new(),
                            meta: crate::passages::SourceMeta {
                                stored_at: None,
                                date: Some(1_800_000_000),
                                tags: vec!["tag-b".to_string(), "tag-c".to_string()],
                            },
                        },
                    ),
                ]),
            )
            .unwrap()
            .unwrap();

        let sources = state
            .passage_sources(&state.id_of("sake"))
            .unwrap()
            .unwrap();
        let entries = state
            .passage_source_entries(&state.id_of("sake"))
            .unwrap()
            .unwrap();
        assert_eq!(
            entries.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
            sources,
            "passage_source_entries must name exactly what passage_sources does"
        );
        let (_, meta_a) = entries.iter().find(|(id, _)| id == "doc-a").unwrap();
        assert_eq!(meta_a.date, Some(1_700_000_000));
        assert_eq!(meta_a.tags, vec!["tag-a".to_string()]);
        let (_, meta_b) = entries.iter().find(|(id, _)| id == "doc-b").unwrap();
        assert_eq!(meta_b.date, Some(1_800_000_000));
        assert_eq!(meta_b.tags, vec!["tag-b".to_string(), "tag-c".to_string()]);

        assert!(
            state.passage_source_entries(&state.id_of("nazo")).is_none(),
            "an unknown context is the outer None"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn annotation_changes_reach_the_change_feed_once_per_real_change() {
        let dir = scratch_dir("annotation-changes");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let id = state.id_of("sake");
        state
            .store_passages(
                &id,
                plain(BTreeMap::from([(
                    "doc".to_string(),
                    "壱。\n\n弐。".to_string(),
                )])),
            )
            .unwrap()
            .unwrap();
        let cursor = match state.context_changes(&id, None, 100).unwrap() {
            crate::registry::ChangesOutcome::Page { next, .. } => next,
            crate::registry::ChangesOutcome::Stale => panic!("a fresh tail is never stale"),
        };

        assert!(
            state
                .annotate(&id, "nope", None, "n".into(), None)
                .unwrap()
                .is_err()
        );
        assert!(
            state
                .annotate(&id, "doc", Some(9), "n".into(), None)
                .unwrap()
                .is_err()
        );
        let written = state
            .annotate(&id, "doc", Some(0), "n".into(), None)
            .unwrap()
            .unwrap();
        assert_eq!(
            state.delete_annotation(&id, "missing").unwrap().unwrap(),
            None
        );
        assert_eq!(
            state.delete_annotation(&id, &written.id).unwrap().unwrap(),
            Some("doc".to_string())
        );
        let restored = [Annotation {
            id: "restored".to_string(),
            paragraph: None,
            body: "back".to_string(),
            text_sha256: "0".repeat(64),
            created_at: 1,
            author: None,
        }];
        let kinds_since_cursor = || match state.context_changes(&id, Some(&cursor), 100).unwrap() {
            crate::registry::ChangesOutcome::Page { events, .. } => events
                .into_iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            crate::registry::ChangesOutcome::Stale => panic!("the cursor must still be live"),
        };
        let changed = || ChangeKind::AnnotationsChanged {
            source_id: "doc".to_string(),
        };
        // Read the feed after each restore, not only at the end: a restore
        // that adds a note must report it, and one that adds none must not,
        // and a single read after both cannot tell which of the two reported.
        assert_eq!(state.restore_annotations(&id, "doc", &restored).unwrap(), 1);
        assert_eq!(kinds_since_cursor(), vec![changed(), changed(), changed()]);
        assert_eq!(state.restore_annotations(&id, "doc", &restored).unwrap(), 0);
        assert_eq!(kinds_since_cursor(), vec![changed(), changed(), changed()]);
        state.retract_source(&id, "doc").unwrap();

        assert_eq!(
            kinds_since_cursor(),
            vec![
                changed(),
                changed(),
                changed(),
                ChangeKind::SourceRetracted {
                    source_id: "doc".to_string()
                },
            ]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_passage_use_keeps_resident_passages_within_the_cache_budget() {
        use crate::registry::test_support::assert_a_later_cache_use_evicts_the_context_used_before as assert_budgeted;

        assert_budgeted("budget-lookup", |state, id| {
            state
                .lookup_passages(id, &["doc".to_string()])
                .unwrap()
                .unwrap();
        });
        assert_budgeted("budget-citation", |state, id| {
            state.citation(id, "doc", 0).unwrap().unwrap();
        });
        assert_budgeted("budget-markers", |state, id| {
            state.resolve_markers(id, [("doc".to_string(), 0)].into_iter());
        });
        assert_budgeted("budget-window", |state, id| {
            state
                .window_source_names(
                    id,
                    &crate::passages::SourceFilter {
                        tags: Vec::new(),
                        since: None,
                        until: None,
                    },
                )
                .unwrap()
                .unwrap();
        });
        assert_budgeted("budget-effective-times", |state, id| {
            state.source_effective_times(id).unwrap().unwrap();
        });
        assert_budgeted("budget-sources", |state, id| {
            state.passage_sources(id).unwrap().unwrap();
        });
        assert_budgeted("budget-source-entries", |state, id| {
            state.passage_source_entries(id).unwrap().unwrap();
        });
        assert_budgeted("budget-annotations", |state, id| {
            state.annotations(id, "doc").unwrap().unwrap();
        });
        assert_budgeted("budget-unheld", |state, id| {
            state
                .unheld_annotation_ids(id, ["absent"].into_iter(), None)
                .unwrap()
                .unwrap();
        });
        assert_budgeted("budget-delete-annotation", |state, id| {
            state.delete_annotation(id, "absent").unwrap().unwrap();
        });
        assert_budgeted("budget-annotate", |state, id| {
            state
                .annotate(id, "doc", None, "note".to_string(), None)
                .unwrap()
                .unwrap();
        });
        assert_budgeted("budget-restore-annotations", |state, id| {
            let restored = [Annotation {
                id: format!("restored-{id}"),
                paragraph: None,
                body: "back".to_string(),
                text_sha256: "0".repeat(64),
                created_at: 1,
                author: None,
            }];
            state.restore_annotations(id, "doc", &restored).unwrap();
        });
        assert_budgeted("budget-store", |state, id| {
            state
                .store_passages(
                    id,
                    plain(BTreeMap::from([("more".to_string(), "追記。".to_string())])),
                )
                .unwrap()
                .unwrap();
        });
    }
}
