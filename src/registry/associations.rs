use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::Ordering;

use taguru::context::Context;
use taguru::deadline::Deadline;

use crate::passages::PassageOnRetract;
use crate::storage::{remove_persisted_file, write_atomic};
use crate::wal::WalOp;

use super::engine::Announcer;
use super::{
    AccessError, AppState, AssocOp, ChangeKind, ImportMarker, PartialWrite, QuotaGate,
    applied_count, apply_in_order, import_marker_path,
};

#[cfg(test)]
thread_local! {
    static BEFORE_PASSAGE_REMOVAL_CHECKPOINT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn arm_before_passage_removal_checkpoint(hook: impl FnOnce() + 'static) {
    BEFORE_PASSAGE_REMOVAL_CHECKPOINT.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
fn hit_before_passage_removal_checkpoint() {
    if let Some(hook) = BEFORE_PASSAGE_REMOVAL_CHECKPOINT.with(|cell| cell.borrow_mut().take()) {
        hook();
    }
}

#[cfg(not(test))]
#[mutants::skip] // dead under cfg(test) — mirrors passages.rs's hit_before_index_fold_checkpoint
fn hit_before_passage_removal_checkpoint() {}

fn announce_source_retracted(entry: &super::Entry, source: &str) {
    entry.changes.lock().push(ChangeKind::SourceRetracted {
        source_id: source.to_string(),
    });
}

impl AppState {
    /// Withdraws one association from a `context` outright — the surgical
    /// correction for a single fact that should never have been
    /// asserted, where [`AppState::retract_source`] would discard the
    /// whole document's contribution. Returns how many attributions
    /// were unlinked, or `None` when the triple names no live edge
    /// (nothing was changed — the caller answers honestly instead of
    /// pretending a write happened).
    pub fn retract_association(
        &self,
        id: &str,
        subject: &str,
        label: &str,
        object: &str,
    ) -> Result<Option<usize>, AccessError> {
        let op = WalOp::RetractAssociation {
            subject: subject.to_string(),
            label: label.to_string(),
            object: object.to_string(),
        };
        self.retract_single_op(id, op, Announcer::Write, |context| {
            context.retract_association(subject, label, object)
        })
    }

    /// The read-only twin of [`Self::retract_source`]'s edge count —
    /// `POST /import?dry_run=true`'s preview of what a retraction would
    /// report, without unlinking anything.
    pub fn count_source_edges(&self, id: &str, source: &str) -> Result<usize, AccessError> {
        self.read_context(id, |context| context.count_source_edges(source))
    }

    /// Withdraws one source from a `context` — its graph contributions and
    /// its registered passage — the per-document differential-sync move:
    /// retract the old version of a changed document, then re-ingest the
    /// new one, instead of rebuilding the whole `context`. Returns how
    /// many associations were touched and whether a passage was removed.
    ///
    /// Brackets [`Self::retract_source_unmarked`]'s two independently
    /// durable writes (the graph's own WAL, then the passage store's)
    /// with the same batch-open marker `apply_batch` uses: a crash
    /// between them would otherwise leave the graph durably retracted
    /// while the passage text survives on disk, undetected by boot or
    /// `taguru inspect` — the same hazard the marker already closes for
    /// a whole import batch, at the smaller two-write scale of a
    /// standalone retraction. `apply_batch` calls
    /// [`Self::retract_source_unmarked`] directly instead of this
    /// method: its own marker already brackets that call along with the
    /// store/associate/alias steps that follow it, and clearing the
    /// marker here too would reopen the batch to the exact gap it
    /// exists to close.
    pub fn retract_source(&self, id: &str, source: &str) -> Result<(usize, bool), AccessError> {
        self.open_import_marker(id, source).map_err(|error| {
            AccessError::Unpersisted(format!(
                "import marker not persisted: {error} — nothing was retracted"
            ))
        })?;
        let (touched, passage_removed, passage_removal_errored) =
            self.retract_source_unmarked(id, source, PassageOnRetract::Remove)?;
        // A genuine passage-store failure must leave the marker in
        // place: clearing it here would erase the only surviving
        // witness (surfaced by boot and `taguru inspect`) that this
        // source's truth is now half-applied — the graph side already
        // retracted, the passage still sitting on disk. "Nothing was
        // there to remove" (raced with a delete, or never had a
        // passage) is not this case and still clears normally.
        if !passage_removal_errored {
            self.clear_import_marker(id, source);
        }
        Ok((touched, passage_removed))
    }

    /// The read-only twin of [`Self::retract_source`] (#437): the same
    /// `(associations_touched, passage_removed)` the real call would
    /// report, with nothing written — no import marker, no WAL op, no
    /// graph mutation, no passage removal. The graph count is
    /// [`crate::context::Context::count_source_edges`], the exact
    /// preview `/import?dry_run=true` already trusts; the passage half
    /// is a presence check. Advisory in the way every preview is: a
    /// write landing between this and the real retraction can change
    /// the numbers.
    pub fn retract_source_preview(
        &self,
        id: &str,
        source: &str,
    ) -> Result<(usize, bool), AccessError> {
        let touched = self.read_context(id, |context| context.count_source_edges(source))?;
        let passage_present = self.budgeted_cache_use(id, |entry| {
            let _fence = entry.read_unless_deleted()?;
            // A passage-store load failure degrades to "no passage" rather
            // than failing the preview: the graph half is the load-bearing
            // number, and the real retraction reports its own passage
            // failure honestly when it happens.
            let store = self.entry_passages(entry, &entry.id).ok()?;
            Some(store.get(source).is_some())
        });
        Ok((touched, passage_present.unwrap_or(false)))
    }

    /// The marker-less core of [`Self::retract_source`] — see there for
    /// behavior and for why only `apply_batch` should call this
    /// directly. The third element of the returned tuple is `true`
    /// only when the passage store's own removal genuinely errored
    /// (store unavailable, or its `retract` call failed) — as opposed
    /// to `false`/`false`, which also covers "there was nothing to
    /// remove." Both callers use it to decide whether clearing their
    /// marker is safe. [`PassageOnRetract::LeaveForReplacement`]
    /// retracts the graph side only, for a batch whose own store
    /// overwrites the passage (#1221).
    pub(crate) fn retract_source_unmarked(
        &self,
        id: &str,
        source: &str,
        passage: PassageOnRetract,
    ) -> Result<(usize, bool, bool), AccessError> {
        let op = WalOp::RetractSource {
            source: source.to_string(),
        };
        // The graph side's own honest no-op/real-change signal — see
        // `retract_single_op`. Deliberately NOT widened by a
        // passage-presence check taken before this write: presence is
        // not removal, and folding a snapshot into `applied` here
        // would advance `graph_revision`/the change feed for a call
        // whose passage-side removal, below, hasn't happened yet and
        // could still fail (#676 review). The feed hears of the
        // retraction once the passage step has run, below.
        //
        // `Some(0)` folds into the no-op too: `Context::retract_source`
        // answers it for a source still interned (it was seen once, and
        // retraction deliberately keeps the name) whose edges an earlier
        // retract already withdrew — nothing changes, so it must not
        // count as applied. Counted, it advanced `graph_revision` and
        // announced a `SourceRetracted` event for a change that never
        // happened. Filtered here
        // rather than in `retract_single_op`: `retract_association`'s
        // `Some(0)` (an edge with only unsourced weight, zeroed with no
        // attribution to unlink) IS a real change.
        let touched = self
            .retract_single_op(id, op, Announcer::Caller, |context| {
                context
                    .retract_source(source)
                    .filter(|&touched| touched > 0)
            })?
            .unwrap_or(0);
        if passage == PassageOnRetract::LeaveForReplacement {
            if touched > 0
                && let Some(entry) = self.lookup_id(id)
            {
                announce_source_retracted(&entry, source);
            }
            return Ok((touched, false, false));
        }
        hit_before_passage_removal_checkpoint();

        let (passage_removed, passage_removal_errored) = self
            .budgeted_cache_use(id, |entry| {
                let _fence = entry.read_unless_deleted()?;
                // The graph retraction above already succeeded; a passage-side
                // failure must not turn it into an error, only into an honest
                // `passage_removed: false` — paired with a `true` third element
                // so a marker-clearing caller can still tell "nothing to
                // remove" and "removal genuinely failed" apart.
                let outcome = match self.entry_passages(entry, &entry.id) {
                    Ok(store) => match store.retract(source) {
                        Ok(retracted) => {
                            if retracted.passage {
                                super::passages::hit_before_index_fold_checkpoint();
                                self.refresh_bm25(
                                    entry,
                                    &store,
                                    std::slice::from_ref(&source.to_string()),
                                );
                                entry.passages_embed_dirty.store(true, Ordering::Relaxed);
                                super::passages::rekey_passage_searches(entry);
                                // Same bump-after-apply as store_passages:
                                // the retraction landed in the log, so the
                                // watermark moved.
                                entry
                                    .passage_revision
                                    .fetch_max(store.watermark(), Ordering::Relaxed);
                            }
                            (retracted.passage, false)
                        }
                        Err(error) => {
                            tracing::warn!("passage for '{source}' not removed from disk: {error}");
                            (false, true)
                        }
                    },
                    Err(error) => {
                        tracing::warn!("passages for '{id}' unavailable during retract: {error}");
                        (false, true)
                    }
                };
                let (passage_removed, _) = outcome;
                if touched > 0 || passage_removed {
                    announce_source_retracted(entry, source);
                }
                Some(outcome)
            })
            .unwrap_or((false, false));
        Ok((touched, passage_removed, passage_removal_errored))
    }

    /// Opens the batch-open marker for one source's import — see
    /// [`import_marker_path`] for what it means while it exists. Called
    /// by `apply_batch` before the batch's first mutation, and by
    /// [`Self::retract_source`] before its own two-write sequence; an
    /// error refuses the operation, because proceeding would silently
    /// reintroduce the undetectable-tear gap the marker exists to close
    /// (and a disk that cannot land a hundred-byte marker is not going
    /// to land the writes either). `write_atomic` makes it durable,
    /// directory entry included, before any tracked write can need it.
    pub fn open_import_marker(&self, id: &str, source: &str) -> io::Result<()> {
        // The opt-out for an idempotent offline importer (issue #443
        // item 2): with re-run-the-sync as the documented recovery,
        // tear detection buys nothing, and this `write_atomic` is 2 of
        // the ~3 fsyncs each imported file costs. Only the open is
        // gated — `clear_import_marker` stays active so a completed
        // batch still heals a stale marker from a marker-enabled run.
        if !self.0.import_markers_enabled {
            return Ok(());
        }
        // The marker sits in the context's file family, so it is
        // addressed by the context's id; a name that no longer
        // resolves means the delete won — nothing to mark.
        let Some(entry) = self.lookup_id(id) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("context '{id}' not found"),
            ));
        };
        let marker = ImportMarker {
            context: id.to_string(),
            source: source.to_string(),
        };
        let body = serde_json::to_vec(&marker).map_err(io::Error::from)?;
        write_atomic(
            &import_marker_path(&self.0.data_dir, &entry.id, source),
            &body,
        )
    }

    /// Removes one source's batch-open marker: the batch completed, or
    /// the operator repaired the tear by retracting the source outright
    /// (either way the source's truth is consistent again). Best
    /// effort, loudly: a marker that cannot be removed only means boot
    /// keeps reporting a tear that is no longer one, until a re-import
    /// or a hand unlink clears it.
    pub fn clear_import_marker(&self, id: &str, source: &str) {
        // A name that no longer resolves means the context (and its
        // markers) are already gone with the family.
        let Some(entry) = self.lookup_id(id) else {
            return;
        };
        let path = import_marker_path(&self.0.data_dir, &entry.id, source);
        if let Err(error) = remove_persisted_file(&path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(
                id,
                source,
                %error,
                "import marker not removed; boot will keep reporting this import as torn",
            );
        }
    }

    /// Applies one document's extracted facts, staging them in the WAL
    /// first. `Ok(Err(PartialWrite))` reproduces the associations
    /// endpoint's historic partial semantics: items before the failing
    /// one are applied, each all-or-nothing in the library.
    pub fn add_associations(
        &self,
        id: &str,
        ops: Vec<AssocOp>,
        deadline: Deadline,
    ) -> Result<Result<usize, PartialWrite>, AccessError> {
        self.add_associations_under(id, ops, deadline, QuotaGate::Check)
    }

    /// [`Self::add_associations`] with the storage-quota gate chosen by
    /// the caller (see [`QuotaGate`]).
    pub(crate) fn add_associations_under(
        &self,
        id: &str,
        ops: Vec<AssocOp>,
        deadline: Deadline,
        gate: QuotaGate,
    ) -> Result<Result<usize, PartialWrite>, AccessError> {
        if deadline.expired() {
            return Err(AccessError::DeadlineExceeded);
        }
        let ops = self.clamp_out_of_range_paragraphs(id, ops);
        let wal_ops: Vec<WalOp> = ops.into_iter().map(WalOp::Associate).collect();
        self.logged_write_under(
            id,
            &wal_ops,
            gate,
            |context| apply_in_order(context, &wal_ops),
            applied_count,
        )
    }

    /// Drops a paragraph locator that falls outside its source's
    /// stored passage, the same silent-drop posture `StoreOutcome`
    /// already applies to out-of-range questions, sections, and
    /// locators. This
    /// is the general-purpose backstop: callers that hand the batch's
    /// passage text to the ingest pipeline get a cheaper, unconditional
    /// clamp there, but a bare HTTP call or a later `add_associations`
    /// against an already-stored source has no such text in hand, so
    /// this checks the resident passage store instead.
    ///
    /// Best-effort like [`AppState::resolve_markers`]: an unknown
    /// `context`, a deleted entry, a source with no stored passage, or a
    /// store load failure all leave `paragraph` as given rather than
    /// fail the write — an unresolved locator is still meaningful
    /// (just without a section label), so this only removes locators
    /// it can positively prove are out of range.
    fn clamp_out_of_range_paragraphs(&self, id: &str, mut ops: Vec<AssocOp>) -> Vec<AssocOp> {
        if !ops.iter().any(|op| op.paragraph.is_some()) {
            return ops;
        }
        self.budgeted_cache_use(id, |entry| {
            let _fence = entry.read_unless_deleted()?;
            let store = self.entry_passages(entry, &entry.id).ok()?;
            for op in &mut ops {
                let Some(paragraph) = op.paragraph else {
                    continue;
                };
                let Some(source) = op.source.as_deref() else {
                    continue;
                };
                let Some(record) = store.get(source) else {
                    continue;
                };
                if paragraph as usize >= record.paragraphs.len() {
                    op.paragraph = None;
                }
            }
            Some(())
        });
        ops
    }

    /// Registers alias batches (concepts then labels, in map order),
    /// staged in the WAL first — the same partial semantics as
    /// associations, with the conflict/capacity distinction preserved
    /// in [`PartialWrite::full`].
    pub fn add_aliases(
        &self,
        id: &str,
        concepts: &BTreeMap<String, String>,
        labels: &BTreeMap<String, String>,
    ) -> Result<Result<usize, PartialWrite>, AccessError> {
        self.add_aliases_under(id, concepts, labels, QuotaGate::Check)
    }

    /// [`Self::add_aliases`] with the storage-quota gate chosen by the
    /// caller (see [`QuotaGate`]).
    pub(crate) fn add_aliases_under(
        &self,
        id: &str,
        concepts: &BTreeMap<String, String>,
        labels: &BTreeMap<String, String>,
        gate: QuotaGate,
    ) -> Result<Result<usize, PartialWrite>, AccessError> {
        let mut wal_ops = Vec::with_capacity(concepts.len() + labels.len());
        for (alias, canonical) in concepts {
            wal_ops.push(WalOp::AliasConcept {
                alias: alias.clone(),
                canonical: canonical.clone(),
            });
        }
        for (alias, canonical) in labels {
            wal_ops.push(WalOp::AliasLabel {
                alias: alias.clone(),
                canonical: canonical.clone(),
            });
        }
        self.logged_write_under(
            id,
            &wal_ops,
            gate,
            |context| apply_in_order(context, &wal_ops),
            applied_count,
        )
    }

    /// Withdraws alias registrations (concept spellings then label
    /// spellings, in the order given), staged in the WAL first — the
    /// same partial semantics as every batch write. `Ok(Ok(n))`
    /// counts spellings withdrawn; canonical names and unknown
    /// spellings are refused as conflicts, never applied silently.
    pub fn remove_aliases(
        &self,
        id: &str,
        concepts: &[String],
        labels: &[String],
    ) -> Result<Result<usize, PartialWrite>, AccessError> {
        let mut wal_ops = Vec::with_capacity(concepts.len() + labels.len());
        for alias in concepts {
            wal_ops.push(WalOp::UnaliasConcept {
                alias: alias.clone(),
            });
        }
        for alias in labels {
            wal_ops.push(WalOp::UnaliasLabel {
                alias: alias.clone(),
            });
        }
        self.logged_write(
            id,
            &wal_ops,
            |context| apply_in_order(context, &wal_ops),
            applied_count,
        )
    }

    /// Shared shape of [`Self::retract_association`] and
    /// [`Self::retract_source_unmarked`]: a single WAL op whose
    /// `operate` closure reports whether it actually touched a live
    /// edge/source via `Option<usize>` — `None` names no live target,
    /// nothing changed (`retract_source_unmarked` maps its own
    /// `Some(0)` no-op onto `None` before it gets here). Unlike
    /// `logged_write`'s other callers (whole batches, where a fixed
    /// `applied_count` of the op count is correct because a batch
    /// write either lands wholesale or fails),
    /// a single retract op can itself be a genuine no-op, so `applied`
    /// here honestly reflects that instead of the `|_| 1` every
    /// earlier version of these two callers hardcoded — the bug this
    /// helper fixes (#676): a no-op retract must not advance
    /// `graph_revision` or emit a change-feed event for a change that
    /// never happened.
    fn retract_single_op(
        &self,
        id: &str,
        op: WalOp,
        announcer: Announcer,
        operate: impl FnOnce(&mut Context) -> Option<usize>,
    ) -> Result<Option<usize>, AccessError> {
        self.logged_write_announced_by(
            id,
            std::slice::from_ref(&op),
            QuotaGate::Check,
            announcer,
            operate,
            |result| result.is_some() as usize,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::registry::ContextMeta;
    use crate::registry::changes::ChangesOutcome;
    use crate::registry::paths::import_marker_paths;
    use crate::registry::test_support::{assoc_op, plain, scratch_dir, stem_on_disk};
    use crate::storage::{clear_persistence_fault, fail_persistence_ops_after};

    /// Standalone `retract_source` — the only path the HTTP endpoint and
    /// the MCP tool ever call — used to bracket its two independently
    /// durable writes (the graph's WAL, then the passage store's) with
    /// nothing: a crash between them left the graph durably retracted
    /// while the passage text survived on disk, invisible to boot or
    /// `taguru inspect`. Every fault point must now leave either a
    /// completed, marker-free retraction, or a surviving marker naming
    /// the tear — never a silent gap between the two stores.
    #[test]
    fn every_standalone_retract_persistence_failure_is_detected_or_completes() {
        let mut exhausted = false;
        for failure in 0..24 {
            let dir = scratch_dir(&format!("retract-fault-{failure}"));
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("doc"))],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            let mut passages = BTreeMap::new();
            passages.insert("doc".to_string(), "杜氏は高瀬。".to_string());
            state
                .store_passages(&state.id_of("sake"), plain(passages))
                .unwrap()
                .unwrap();

            fail_persistence_ops_after(failure);
            let first = state.retract_source(&state.id_of("sake"), "doc");
            let past_end = clear_persistence_fault();
            let marker = import_marker_path(&dir, &state.stem_of("sake").unwrap(), "doc");

            if past_end {
                assert!(
                    first.is_ok(),
                    "the past-end attempt must complete: {first:?}"
                );
                assert!(!marker.exists());
            } else {
                match &first {
                    // A witness must survive whenever the graph side may
                    // already be durably retracted while the passage side
                    // never ran: any refusal other than the marker write
                    // itself failing (which leaves nothing behind to
                    // witness, since nothing happened yet).
                    Err(AccessError::Unpersisted(message)) => {
                        let before_marker = message.contains("import marker");
                        assert_eq!(
                            marker.exists(),
                            !before_marker,
                            "a stopped retraction at step {failure} lost its tear witness: {first:?}"
                        );
                    }
                    // The graph write itself never swallows a failure —
                    // the only way this call can succeed while a fault
                    // fired somewhere is a passage-side failure folded
                    // into an honest `passage_removed: false`. The
                    // witness must survive exactly that swallow, or the
                    // half-applied state it names (graph retracted,
                    // passage still on disk) becomes permanently
                    // invisible to boot and `taguru inspect`.
                    Ok(_) => {
                        assert!(
                            marker.exists(),
                            "a swallowed passage failure at step {failure} still cleared \
                             the tear witness: {first:?}"
                        );
                    }
                    Err(_) => {}
                }
                // Retracting again is the documented repair, and
                // retract_source is idempotent per-source, so it is
                // exact even when the injected failure was swallowed
                // internally or only prevented marker cleanup.
                state.retract_source(&state.id_of("sake"), "doc").unwrap();
                assert!(
                    !marker.exists(),
                    "repair did not clear failure step {failure}"
                );
            }

            // A fully retracted edge stays (storage is append-only) but
            // nets to zero attributions — the same end-state
            // `retract_source_withdraws_its_contributions` checks.
            let attributions_gone = state
                .read_context(&state.id_of("sake"), |context| {
                    context.query(Some("蔵"), None, Some("高瀬"))[0]
                        .attributions
                        .is_empty()
                })
                .unwrap();
            assert!(
                attributions_gone,
                "retry at step {failure} did not retract the association"
            );
            let (found, missing, _) = state
                .lookup_passages(&state.id_of("sake"), &["doc".to_string()])
                .unwrap()
                .unwrap();
            assert!(
                !found.contains_key("doc") && missing == vec!["doc".to_string()],
                "retry at step {failure} did not retract the passage"
            );

            drop(state);
            let _ = fs::remove_dir_all(&dir);

            if past_end {
                exhausted = true;
                break;
            }
        }
        assert!(exhausted, "standalone retraction exceeded the sweep bound");
    }

    /// The import batch-open marker: opened before a batch's first
    /// mutation, cleared only after its last — while it exists, boot
    /// and inspect can name a half-applied source nothing else sees.
    #[test]
    fn import_markers_open_clear_and_sweep_with_their_context() {
        let dir = scratch_dir("import-markers");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        let stem = state.stem_of("sake").unwrap();
        state
            .open_import_marker(&state.id_of("sake"), "doc-1")
            .unwrap();
        let marker = import_marker_path(&dir, &stem, "doc-1");
        assert!(marker.exists(), "open writes the marker");
        // Distinct sources get distinct files — concurrent imports of
        // one context never race on a shared marker.
        state
            .open_import_marker(&state.id_of("sake"), "doc-2")
            .unwrap();
        assert_eq!(import_marker_paths(&dir, &stem).len(), 2);
        // The content names the pair, so reports never decode filenames.
        let parsed: ImportMarker = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        assert_eq!(
            (parsed.context.as_str(), parsed.source.as_str()),
            (stem.as_str(), "doc-1"),
            "the marker names the id — the same stem its file name carries"
        );

        state.clear_import_marker(&state.id_of("sake"), "doc-1");
        assert!(!marker.exists(), "clear removes exactly its own marker");
        assert_eq!(import_marker_paths(&dir, &stem).len(), 1);

        // Deletion takes the survivors with the family: a marker must
        // not have boot report a tear in a context that is gone.
        state.delete(&state.id_of("sake")).unwrap().unwrap();
        assert!(
            import_marker_paths(&dir, &stem).is_empty(),
            "delete sweeps markers"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// CodeRabbit review on PR #681 (issue #676): a source the graph
    /// side never saw (`Context::retract_source` returns `None` for a
    /// source this `context` never associated anything from, per its own
    /// doc — a genuine graph-side no-op, distinct from a `Some(0)` for
    /// a source that WAS seen but now carries zero live edges) but
    /// whose passage removal genuinely fails must not advance
    /// `graph_revision` or the change feed either. An earlier version
    /// of the fix took a passage-PRESENCE snapshot before the graph
    /// write and folded that into `applied` — which would still
    /// advance both here, since presence isn't removal. The current
    /// design instead has the passage side push its own event only
    /// once its removal actually lands (see `retract_source_unmarked`),
    /// so this failure path never reaches the feed at all. Sweeps
    /// `fail_persistence_ops_after` to land on "the graph write itself
    /// lands (as a no-op), but the passage removal right after it
    /// fails."
    #[test]
    fn a_failed_passage_removal_after_an_already_gone_graph_edge_does_not_advance_the_revision_or_feed()
     {
        let mut exercised_target_case = false;
        let mut exhausted = false;
        for failure in 0..24 {
            let dir = scratch_dir(&format!("retract-source-passage-fault-{failure}"));
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            // No association ever names this source: the graph side
            // has never seen it, so `Context::retract_source` returns
            // `None`, not `Some(0)`. `store_passages` is its own store,
            // independent of the graph's `source_ids` — this is the
            // only way to get a passage present with the graph side
            // still a genuine no-op.
            let mut passages = BTreeMap::new();
            passages.insert("doc".to_string(), "杜氏は高瀬。".to_string());
            state
                .store_passages(&state.id_of("sake"), plain(passages))
                .unwrap()
                .unwrap();

            let before = state.directory_entry("sake").unwrap().revision.graph;
            let cursor = match state
                .context_changes(&state.id_of("sake"), None, 100)
                .unwrap()
            {
                ChangesOutcome::Page { next, .. } => next,
                ChangesOutcome::Stale => panic!("a fresh context's cursor must not be stale"),
            };

            fail_persistence_ops_after(failure);
            let outcome = state.retract_source_unmarked(
                &state.id_of("sake"),
                "doc",
                PassageOnRetract::Remove,
            );
            let past_end = clear_persistence_fault();

            if past_end {
                exhausted = true;
                drop(state);
                let _ = fs::remove_dir_all(&dir);
                break;
            }

            // Only "the graph write landed (a genuine no-op), the
            // passage removal failed" is this test's target — a
            // graph-write failure itself short-circuits above (`?`),
            // and a case where the passage removal actually succeeded
            // isn't a failure to guard against.
            if let Ok((touched, passage_removed, passage_removal_errored)) = outcome
                && touched == 0
                && !passage_removed
                && passage_removal_errored
            {
                exercised_target_case = true;
                let after = state.directory_entry("sake").unwrap().revision.graph;
                assert_eq!(
                    before, after,
                    "failure {failure}: a failed passage removal after an \
                     already-gone graph edge must not advance graph_revision"
                );
                match state
                    .context_changes(&state.id_of("sake"), Some(&cursor), 100)
                    .unwrap()
                {
                    ChangesOutcome::Page { events, .. } => assert!(
                        events.is_empty(),
                        "failure {failure}: must not emit a change-feed event"
                    ),
                    ChangesOutcome::Stale => panic!("the cursor must still be live"),
                }
            }

            drop(state);
            let _ = fs::remove_dir_all(&dir);
        }
        assert!(exhausted, "the fault sweep never reached completion");
        assert!(
            exercised_target_case,
            "the fault sweep never hit the target case (graph no-op, \
             passage removal failed) — widen the range or check the \
             fault-injection points still line up"
        );
    }

    /// #676: `retract_association` naming no live edge must report
    /// `None` (already covered by the type) AND leave `graph_revision`
    /// and the change feed untouched — before `retract_single_op`,
    /// the hardcoded `|_| 1` `applied` count advanced both for a
    /// retraction that changed nothing.
    #[test]
    fn a_no_op_retract_association_does_not_advance_the_graph_revision_or_change_feed() {
        let dir = scratch_dir("retract-association-no-op-revision");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("doc"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let before = state.directory_entry("sake").unwrap().revision.graph;
        let cursor = match state
            .context_changes(&state.id_of("sake"), None, 100)
            .unwrap()
        {
            ChangesOutcome::Page { next, .. } => next,
            ChangesOutcome::Stale => panic!("a fresh context's cursor must not be stale"),
        };

        // Names no live edge: "蔵" and "杜氏" are real, but this
        // triple was never asserted.
        let outcome = state
            .retract_association(&state.id_of("sake"), "蔵", "杜氏", "存在しない")
            .unwrap();
        assert_eq!(outcome, None, "a no-op retract must report None honestly");

        let after = state.directory_entry("sake").unwrap().revision.graph;
        assert_eq!(
            before, after,
            "a no-op retract_association must not advance graph_revision"
        );
        match state
            .context_changes(&state.id_of("sake"), Some(&cursor), 100)
            .unwrap()
        {
            ChangesOutcome::Page { events, more, .. } => {
                assert!(
                    events.is_empty(),
                    "a no-op retract_association must not emit a change-feed event"
                );
                assert!(!more);
            }
            ChangesOutcome::Stale => panic!("the cursor must still be live"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// The `retract_source`/`retract_source_unmarked` twin of
    /// `a_no_op_retract_association_does_not_advance_the_graph_revision_or_change_feed`
    /// (#676).
    #[test]
    fn a_no_op_retract_source_does_not_advance_the_graph_revision_or_change_feed() {
        let dir = scratch_dir("retract-source-no-op-revision");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("doc"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let before = state.directory_entry("sake").unwrap().revision.graph;
        let cursor = match state
            .context_changes(&state.id_of("sake"), None, 100)
            .unwrap()
        {
            ChangesOutcome::Page { next, .. } => next,
            ChangesOutcome::Stale => panic!("a fresh context's cursor must not be stale"),
        };

        // Names a source that was never ingested.
        let (touched, passage_removed) = state
            .retract_source(&state.id_of("sake"), "never-existed")
            .unwrap();
        assert_eq!(touched, 0);
        assert!(!passage_removed);

        let after = state.directory_entry("sake").unwrap().revision.graph;
        assert_eq!(
            before, after,
            "a no-op retract_source must not advance graph_revision"
        );
        match state
            .context_changes(&state.id_of("sake"), Some(&cursor), 100)
            .unwrap()
        {
            ChangesOutcome::Page { events, more, .. } => {
                assert!(
                    events.is_empty(),
                    "a no-op retract_source must not emit a change-feed event"
                );
                assert!(!more);
            }
            ChangesOutcome::Stale => panic!("the cursor must still be live"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// The `Some(0)` half of the no-op contract above: a source the
    /// graph DID see once stays interned after its first retract, so a
    /// repeat retract hit `Context::retract_source`'s `Some(0)`, which
    /// `retract_single_op` counted as applied — advancing
    /// `graph_revision` and pushing a `SourceRetracted` event for a
    /// retraction that changed nothing.
    #[test]
    fn a_repeated_retract_source_does_not_advance_the_graph_revision_or_change_feed() {
        let dir = scratch_dir("retract-source-repeat-no-op-revision");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("doc"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let (touched, _) = state.retract_source(&state.id_of("sake"), "doc").unwrap();
        assert_eq!(touched, 1, "the first retract withdraws the one edge");

        let before = state.directory_entry("sake").unwrap().revision.graph;
        let cursor = match state
            .context_changes(&state.id_of("sake"), None, 100)
            .unwrap()
        {
            ChangesOutcome::Page { next, .. } => next,
            ChangesOutcome::Stale => panic!("a fresh context's cursor must not be stale"),
        };

        let (touched, passage_removed) = state.retract_source(&state.id_of("sake"), "doc").unwrap();
        assert_eq!(touched, 0);
        assert!(!passage_removed);

        let after = state.directory_entry("sake").unwrap().revision.graph;
        assert_eq!(
            before, after,
            "a repeated retract_source must not advance graph_revision"
        );
        match state
            .context_changes(&state.id_of("sake"), Some(&cursor), 100)
            .unwrap()
        {
            ChangesOutcome::Page { events, more, .. } => {
                assert!(
                    events.is_empty(),
                    "a repeated retract_source must not emit a change-feed event"
                );
                assert!(!more);
            }
            ChangesOutcome::Stale => panic!("the cursor must still be live"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// A source whose graph edges were already withdrawn but whose
    /// passage comes off now is one real change — exactly one
    /// `SourceRetracted`. Before, the graph side's `Some(0)` counted as
    /// applied (one event from the write) AND left `touched == 0`, so
    /// the passage branch pushed a second.
    #[test]
    fn retracting_a_passage_after_its_graph_edges_emits_exactly_one_event() {
        let dir = scratch_dir("retract-source-passage-after-graph");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("doc"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        // Withdraw the graph side alone, leaving "doc" interned.
        let (touched, _) = state.retract_source(&state.id_of("sake"), "doc").unwrap();
        assert_eq!(touched, 1);
        let mut passages = BTreeMap::new();
        passages.insert("doc".to_string(), "杜氏は高瀬。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let before = state.directory_entry("sake").unwrap().revision.graph;
        let cursor = match state
            .context_changes(&state.id_of("sake"), None, 100)
            .unwrap()
        {
            ChangesOutcome::Page { next, .. } => next,
            ChangesOutcome::Stale => panic!("a fresh context's cursor must not be stale"),
        };

        let (touched, passage_removed) = state.retract_source(&state.id_of("sake"), "doc").unwrap();
        assert_eq!(touched, 0);
        assert!(passage_removed);

        assert_eq!(
            state.directory_entry("sake").unwrap().revision.graph,
            before,
            "only the passage moved; the graph revision must not"
        );
        match state
            .context_changes(&state.id_of("sake"), Some(&cursor), 100)
            .unwrap()
        {
            ChangesOutcome::Page { events, .. } => {
                let retracted = events
                    .iter()
                    .filter(|event| matches!(event.kind, ChangeKind::SourceRetracted { .. }))
                    .count();
                assert_eq!(retracted, 1, "one real change, one event: {events:?}");
            }
            ChangesOutcome::Stale => panic!("the cursor must still be live"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// #678: the graph half of the preview is load-bearing (its own
    /// `read_context` call fails outright on a bad `context`), but a
    /// passage-store load failure degrades to "no passage" rather than
    /// failing the whole preview — the doc comment's own contract.
    /// The `read_unless_deleted` early return between those two is a
    /// genuine race window (a concurrent delete landing between the
    /// graph read above it and this fresh `lookup`) that no
    /// single-threaded test can hit deterministically without a new
    /// fault-injection hook; not exercised here.
    #[test]
    fn retract_source_preview_reports_the_graph_count_and_degrades_passage_presence_on_a_load_failure()
     {
        let dir = scratch_dir("retract-source-preview");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("doc"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .store_passages(
                &state.id_of("sake"),
                plain(BTreeMap::from([(
                    "doc".to_string(),
                    "杜氏は高瀬。".to_string(),
                )])),
            )
            .unwrap()
            .unwrap();

        assert_eq!(
            state
                .retract_source_preview(&state.id_of("sake"), "doc")
                .unwrap(),
            (1, true),
            "a resident passage store reports the edge count and presence honestly"
        );

        state.flush_dirty();
        let log = crate::registry::passages_wal_path(&dir, &state.stem_of("sake").unwrap());
        drop(state);
        let mut corrupt = fs::read(&log).unwrap();
        corrupt.splice(0..0, *b"not json\n"); // a corrupt INTERIOR line
        fs::write(&log, &corrupt).unwrap();

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert_eq!(
            state
                .retract_source_preview(&state.id_of("sake"), "doc")
                .unwrap(),
            (1, false),
            "a passage-store load failure degrades to no-passage, not an error"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// #678: `add_associations` itself, standalone — every other test
    /// in this file only calls it as setup and `.unwrap().unwrap()`s
    /// past the return value.
    #[test]
    fn add_associations_refuses_an_already_expired_deadline_and_otherwise_reports_its_own_applied_count()
     {
        let dir = scratch_dir("add-associations-contract");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();

        let already_expired = Deadline::after(std::time::Duration::ZERO);
        let refused = state.add_associations(
            &state.id_of("sake"),
            vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("doc"))],
            already_expired,
        );
        assert!(
            matches!(refused, Err(AccessError::DeadlineExceeded)),
            "an already-expired deadline must refuse before any op runs: {refused:?}"
        );
        let untouched = state
            .read_context(&state.id_of("sake"), |context| {
                context.query(Some("蔵"), None, Some("高瀬")).is_empty()
            })
            .unwrap();
        assert!(untouched, "a refused batch must not have written anything");

        let applied = state
            .add_associations(
                &state.id_of("sake"),
                vec![
                    assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("doc")),
                    assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("doc")),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(applied, 2, "a fully-applied batch reports its own op count");

        let _ = fs::remove_dir_all(&dir);
    }

    /// #678: every early return in `clamp_out_of_range_paragraphs` is
    /// best-effort per its own doc — an unknown `context`, a deleted
    /// entry, and a passage-store load failure all leave `paragraph`
    /// as given rather than fail the write. Only a paragraph this
    /// function can positively prove out of range against a resident,
    /// healthy store gets cleared.
    #[test]
    fn clamp_out_of_range_paragraphs_only_clears_what_it_can_positively_prove_out_of_range() {
        fn op_with_paragraph(paragraph: u32) -> AssocOp {
            AssocOp {
                subject: "蔵".to_string(),
                label: "杜氏".to_string(),
                object: "高瀬".to_string(),
                weight: 1.0,
                source: Some("doc".to_string()),
                paragraph: Some(paragraph),
            }
        }

        // (a) Unknown context: `lookup` fails, the op passes through.
        let dir = scratch_dir("clamp-paragraphs");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let unchanged = state.clamp_out_of_range_paragraphs(
            &state.id_of("no-such-context"),
            vec![op_with_paragraph(99)],
        );
        assert_eq!(
            unchanged[0].paragraph,
            Some(99),
            "an unknown context must not clamp anything"
        );

        // (b) A deleted entry: `lookup` still finds it (the directory
        // entry survives tombstoning) but `read_unless_deleted` refuses.
        state.create("sake", ContextMeta::default()).unwrap();
        {
            let entry = state.lookup_named("sake").unwrap();
            let mut inner = entry.inner.write();
            state.tombstone_locked(&mut inner, &entry);
        }
        let unchanged =
            state.clamp_out_of_range_paragraphs(&state.id_of("sake"), vec![op_with_paragraph(99)]);
        assert_eq!(
            unchanged[0].paragraph,
            Some(99),
            "a deleted entry must not clamp anything"
        );
        let _ = fs::remove_dir_all(&dir);

        // (c) A passage-store load failure: same corrupt-log technique
        // as `a_failed_passage_load_is_quarantined_like_the_image`.
        let dir = scratch_dir("clamp-paragraphs-load-failure");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            state
                .store_passages(
                    &state.id_of("sake"),
                    plain(BTreeMap::from([(
                        "doc".to_string(),
                        "段落1\n\n段落2".to_string(),
                    )])),
                )
                .unwrap()
                .unwrap();
            state.flush_dirty();
        }
        let log = crate::registry::passages_wal_path(&dir, &stem_on_disk(&dir, "sake"));
        let healthy = fs::read(&log).unwrap();
        let mut corrupt = healthy.clone();
        corrupt.splice(0..0, *b"not json\n");
        fs::write(&log, &corrupt).unwrap();

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let unchanged =
            state.clamp_out_of_range_paragraphs(&state.id_of("sake"), vec![op_with_paragraph(1)]);
        assert_eq!(
            unchanged[0].paragraph,
            Some(1),
            "a load failure must not clamp anything"
        );
        drop(state);

        // (d) A healthy, resident store: the in-range paragraph
        // survives untouched, only the out-of-range one is cleared.
        fs::write(&log, &healthy).unwrap();
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let clamped = state.clamp_out_of_range_paragraphs(
            &state.id_of("sake"),
            vec![op_with_paragraph(1), op_with_paragraph(2)],
        );
        assert_eq!(
            clamped[0].paragraph,
            Some(1),
            "index 1 is the store's last paragraph, still in range"
        );
        assert_eq!(
            clamped[1].paragraph, None,
            "index 2 is past the store's two paragraphs"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    fn warnings_while(run: impl FnOnce()) -> String {
        let logs = crate::registry::test_support::capture_logs(tracing::Level::WARN);
        run();
        logs.text()
    }

    #[test]
    fn clearing_a_marker_warns_only_when_the_removal_fails_for_another_reason() {
        let dir = scratch_dir("clear-marker-warning");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        let id = state.id_of("sake");
        let marker = import_marker_path(&dir, &state.stem_of("sake").unwrap(), "doc");

        let absent = warnings_while(|| state.clear_import_marker(&id, "doc"));
        assert_eq!(absent, "", "no marker to remove is not a failure");

        state.open_import_marker(&id, "doc").unwrap();
        fail_persistence_ops_after(0);
        let refused = warnings_while(|| state.clear_import_marker(&id, "doc"));
        clear_persistence_fault();
        assert!(refused.contains("import marker not removed"), "{refused}");
        assert!(marker.exists());

        let cleared = warnings_while(|| state.clear_import_marker(&id, "doc"));
        assert_eq!(cleared, "");
        assert!(!marker.exists());
    }

    fn feed_cursor(state: &AppState, id: &str) -> String {
        match state.context_changes(id, None, 100).unwrap() {
            ChangesOutcome::Page { next, .. } => next,
            ChangesOutcome::Stale => panic!("a fresh cursor must not be stale"),
        }
    }

    fn retractions_since(state: &AppState, id: &str, cursor: &str) -> Vec<String> {
        match state.context_changes(id, Some(cursor), 1000).unwrap() {
            ChangesOutcome::Page { events, .. } => events
                .into_iter()
                .filter_map(|event| match event.kind {
                    ChangeKind::SourceRetracted { source_id } => Some(source_id),
                    _ => None,
                })
                .collect(),
            ChangesOutcome::Stale => panic!("the cursor must still be live"),
        }
    }

    fn passage_is_readable(state: &AppState, id: &str, source: &str) -> bool {
        let (found, _, _) = state
            .lookup_passages(id, &[source.to_string()])
            .unwrap()
            .unwrap();
        found.contains_key(source)
    }

    fn sources_found_by_search(state: &AppState, id: &str) -> Vec<String> {
        state
            .search_passages(id, "杜氏", 1000, None, None, Deadline::unbounded())
            .unwrap()
            .unwrap()
            .hits
            .into_iter()
            .map(|hit| hit.source)
            .collect()
    }

    fn passage_search_key(state: &AppState, id: &str) -> crate::registry::RetrievalKey {
        state
            .retrieval_key(
                crate::metrics::RetrievalCacheOp::SearchPassages,
                &[id.to_string()],
                Some("params".to_string()),
            )
            .unwrap()
    }

    fn store_passage(state: &AppState, id: &str, source: &str) {
        state
            .store_passages(
                id,
                plain(BTreeMap::from([(
                    source.to_string(),
                    "杜氏は高瀬。".to_string(),
                )])),
            )
            .unwrap()
            .unwrap();
    }

    fn add_edge_from(state: &AppState, id: &str, source: &str) {
        state
            .add_associations(
                id,
                vec![assoc_op("蔵", "杜氏", source, 1.0, Some(source))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
    }

    #[test]
    fn a_source_retraction_is_announced_only_after_its_passage_left_the_store_and_the_index() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let dir = scratch_dir("retract-announce-order");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        let id = state.id_of("sake");
        add_edge_from(&state, &id, "doc");
        store_passage(&state, &id, "doc");
        assert_eq!(sources_found_by_search(&state, &id), ["doc"]);
        let cursor = feed_cursor(&state, &id);

        let seen_before_removal = Rc::new(RefCell::new(None));
        let seen_before_index_fold = Rc::new(RefCell::new(None));
        arm_before_passage_removal_checkpoint({
            let (state, id, cursor) = (state.clone(), id.clone(), cursor.clone());
            let seen = Rc::clone(&seen_before_removal);
            move || {
                *seen.borrow_mut() = Some((
                    retractions_since(&state, &id, &cursor),
                    passage_is_readable(&state, &id, "doc"),
                ));
            }
        });
        crate::registry::test_support::arm_before_index_fold_checkpoint({
            let (state, id, cursor) = (state.clone(), id.clone(), cursor.clone());
            let seen = Rc::clone(&seen_before_index_fold);
            move || *seen.borrow_mut() = Some(retractions_since(&state, &id, &cursor))
        });

        assert_eq!(state.retract_source(&id, "doc").unwrap(), (1, true));

        assert_eq!(
            seen_before_removal.borrow_mut().take(),
            Some((Vec::new(), true)),
            "while the passage is still readable the feed must stay silent"
        );
        assert_eq!(
            seen_before_index_fold.borrow_mut().take(),
            Some(Vec::new()),
            "while the search index still holds the passage the feed must stay silent"
        );
        assert_eq!(retractions_since(&state, &id, &cursor), ["doc"]);
        assert!(!passage_is_readable(&state, &id, "doc"));
        assert_eq!(sources_found_by_search(&state, &id), Vec::<String>::new());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reader_following_the_feed_never_reads_the_passage_of_an_announced_retraction() {
        use std::sync::atomic::AtomicBool;

        const SOURCES: usize = 60;
        let dir = scratch_dir("retract-announce-concurrent");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        let id = state.id_of("sake");
        let sources: Vec<String> = (0..SOURCES).map(|index| format!("doc-{index}")).collect();
        for (index, source) in sources.iter().enumerate() {
            if index % 2 == 0 {
                add_edge_from(&state, &id, source);
            }
            store_passage(&state, &id, source);
        }
        assert_eq!(sources_found_by_search(&state, &id).len(), SOURCES);
        let cursor = feed_cursor(&state, &id);
        let done = AtomicBool::new(false);
        let search_key_before_retracting = parking_lot::Mutex::new(BTreeMap::new());

        let followed = std::thread::scope(|scope| {
            let followers: Vec<_> = (0..3)
                .map(|_| {
                    scope.spawn(|| {
                        let mut cursor = cursor.clone();
                        let mut announced = Vec::new();
                        loop {
                            let finished = done.load(Ordering::Relaxed);
                            let ChangesOutcome::Page { events, next, .. } =
                                state.context_changes(&id, Some(&cursor), 1000).unwrap()
                            else {
                                panic!("the cursor must still be live");
                            };
                            cursor = next;
                            for event in events {
                                if let ChangeKind::SourceRetracted { source_id } = event.kind {
                                    assert!(
                                        !passage_is_readable(&state, &id, &source_id),
                                        "'{source_id}' was announced while still readable"
                                    );
                                    assert!(
                                        !sources_found_by_search(&state, &id).contains(&source_id),
                                        "'{source_id}' was announced while a search still found it"
                                    );
                                    assert_ne!(
                                        search_key_before_retracting.lock().get(&source_id),
                                        Some(&passage_search_key(&state, &id)),
                                        "'{source_id}' was announced while a cached search page \
                                         holding it could still be served"
                                    );
                                    announced.push(source_id);
                                }
                            }
                            if finished {
                                return announced;
                            }
                        }
                    })
                })
                .collect();
            for source in &sources {
                search_key_before_retracting
                    .lock()
                    .insert(source.clone(), passage_search_key(&state, &id));
                state.retract_source(&id, source).unwrap();
            }
            done.store(true, Ordering::Relaxed);
            followers
                .into_iter()
                .map(|follower| follower.join().unwrap())
                .collect::<Vec<_>>()
        });

        for announced in followed {
            assert_eq!(announced, sources, "one event per retraction, in order");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_kind_of_source_retraction_is_announced_exactly_once() {
        let dir = scratch_dir("retract-announce-once");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        let id = state.id_of("sake");
        add_edge_from(&state, &id, "edges-and-passage");
        store_passage(&state, &id, "edges-and-passage");
        add_edge_from(&state, &id, "edges-only");
        store_passage(&state, &id, "passage-only");
        add_edge_from(&state, &id, "replaced");
        store_passage(&state, &id, "replaced");
        store_passage(&state, &id, "replaced-without-edges");

        let announced_by = |source: &str, passage: PassageOnRetract| {
            let cursor = feed_cursor(&state, &id);
            let outcome = state.retract_source_unmarked(&id, source, passage).unwrap();
            (outcome, retractions_since(&state, &id, &cursor))
        };

        assert_eq!(
            announced_by("edges-and-passage", PassageOnRetract::Remove),
            ((1, true, false), vec!["edges-and-passage".to_string()])
        );
        assert_eq!(
            announced_by("edges-only", PassageOnRetract::Remove),
            ((1, false, false), vec!["edges-only".to_string()])
        );
        assert_eq!(
            announced_by("passage-only", PassageOnRetract::Remove),
            ((0, true, false), vec!["passage-only".to_string()])
        );
        assert_eq!(
            announced_by("replaced", PassageOnRetract::LeaveForReplacement),
            ((1, false, false), vec!["replaced".to_string()])
        );
        assert_eq!(
            announced_by(
                "replaced-without-edges",
                PassageOnRetract::LeaveForReplacement
            ),
            ((0, false, false), Vec::new())
        );
        assert_eq!(
            announced_by("never-stored", PassageOnRetract::Remove),
            ((0, false, false), Vec::new())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_retraction_whose_passage_removal_fails_is_announced_once_and_again_when_a_retry_removes_it()
     {
        let mut exercised_target_case = false;
        for failure in 0..24 {
            let dir = scratch_dir(&format!("retract-announce-fault-{failure}"));
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            let id = state.id_of("sake");
            add_edge_from(&state, &id, "doc");
            store_passage(&state, &id, "doc");
            let cursor = feed_cursor(&state, &id);

            fail_persistence_ops_after(failure);
            let outcome = state.retract_source_unmarked(&id, "doc", PassageOnRetract::Remove);
            let past_end = clear_persistence_fault();

            match outcome {
                Err(_) => {
                    assert_eq!(
                        retractions_since(&state, &id, &cursor),
                        Vec::<String>::new(),
                        "failure {failure}: a refused retraction changed nothing to announce"
                    );
                    assert!(passage_is_readable(&state, &id, "doc"));
                }
                Ok((touched, passage_removed, passage_removal_errored)) => {
                    assert_eq!(touched, 1);
                    assert_eq!(
                        retractions_since(&state, &id, &cursor),
                        ["doc"],
                        "failure {failure}: the graph change is announced exactly once"
                    );
                    assert_eq!(passage_is_readable(&state, &id, "doc"), !passage_removed);
                    if passage_removal_errored {
                        exercised_target_case = true;
                        assert!(!passage_removed);
                        assert_eq!(
                            state
                                .retract_source_unmarked(&id, "doc", PassageOnRetract::Remove)
                                .unwrap(),
                            (0, true, false)
                        );
                        assert_eq!(
                            retractions_since(&state, &id, &cursor),
                            ["doc", "doc"],
                            "failure {failure}: the retry that removes the passage tells \
                             a follower to read again"
                        );
                        assert!(!passage_is_readable(&state, &id, "doc"));
                    }
                }
            }

            drop(state);
            let _ = fs::remove_dir_all(&dir);
            if past_end {
                break;
            }
        }
        assert!(
            exercised_target_case,
            "the fault sweep never failed the passage removal after the graph write"
        );
    }

    #[test]
    fn the_retraction_paths_keep_resident_passages_within_the_cache_budget() {
        use crate::registry::test_support::assert_a_later_cache_use_evicts_the_context_used_before as assert_budgeted;

        assert_budgeted("budget-retract-preview", |state, id| {
            state.retract_source_preview(id, "doc").unwrap();
        });
        assert_budgeted("budget-clamp", |state, id| {
            state.clamp_out_of_range_paragraphs(
                id,
                vec![AssocOp {
                    subject: "蔵".to_string(),
                    label: "杜氏".to_string(),
                    object: "高瀬".to_string(),
                    weight: 1.0,
                    source: Some("doc".to_string()),
                    paragraph: Some(0),
                }],
            );
        });
        assert_budgeted("budget-retract-absent", |state, id| {
            state
                .retract_source_unmarked(id, "absent", PassageOnRetract::Remove)
                .unwrap();
        });
    }
}
