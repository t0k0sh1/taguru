use super::*;

#[cfg(test)]
thread_local! {
    static FLUSH_STAGED_CHECKPOINT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn arm_flush_staged_checkpoint(hook: impl FnOnce() + 'static) {
    FLUSH_STAGED_CHECKPOINT.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
fn hit_flush_staged_checkpoint() {
    if let Some(hook) = FLUSH_STAGED_CHECKPOINT.with(|cell| cell.borrow_mut().take()) {
        hook();
    }
}

#[cfg(not(test))]
#[mutants::skip] // dead under cfg(test) — mirrors lifecycle.rs's hit_rename_halves_checkpoint
fn hit_flush_staged_checkpoint() {}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Announcer {
    Write,
    Caller,
}

impl AppState {
    /// Persists a dirty resident index. Derived data: a failed save
    /// re-marks and warns — the next tick retries, and the worst case
    /// is one re-tokenization on some future load. The fence keeps a
    /// racing delete from finding its file recreated.
    fn flush_bm25(&self, name: &str, entry: &Entry) {
        // A replica's rebuilt index stays memory-only: its sidecar is
        // the manifest's bytes, and a local rewrite would only diverge
        // the cache into refetch churn on the next tailed diff.
        if self.is_replica() {
            return;
        }
        if !entry.bm25_dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let Some(_fence) = entry.read_unless_deleted() else {
            return;
        };
        let bytes = {
            let guard = entry.bm25.read();
            match &*guard {
                Some(index) => index.to_bytes(),
                // Dropped since (eviction): its own save path ran.
                None => return,
            }
        };
        if let Err(error) = write_atomic(&bm25_path(&self.0.data_dir, &entry.id), &bytes) {
            entry.bm25_dirty.store(true, Ordering::Relaxed);
            tracing::warn!("BM25 index for '{name}' not persisted (will retry): {error}");
        }
    }

    fn settle_vector_saves(&self, entry: &Entry, due: fn(&OwedSave) -> bool) {
        let glosses_due = due(&entry.vectors_save);
        let passages_due = due(&entry.passage_vectors_save);
        if self.is_replica() || !(glosses_due || passages_due) {
            return;
        }
        let Some(fence) = entry.read_unless_deleted() else {
            return;
        };
        let name = &fence.name;
        if glosses_due
            && let Err(error) = entry.vectors_save.settle(&entry.vectors, |store| {
                store.save(&vectors_path(&self.0.data_dir, &entry.id))
            })
        {
            tracing::warn!("gloss vectors for '{name}' not persisted (will retry): {error}");
        }
        if passages_due
            && let Err(error) = entry
                .passage_vectors_save
                .settle(&entry.passage_vectors, |store| {
                    store.save(&pvectors_path(&self.0.data_dir, &entry.id))
                })
        {
            tracing::warn!("passage vectors for '{name}' not persisted (will retry): {error}");
        }
    }
}

impl AppState {
    /// Persists every dirty `context` and returns the names it flushed —
    /// the periodic flusher feeds those into the auto embedding refresh
    /// when that is enabled. Called once more on graceful shutdown; a
    /// failed save is retried on the next tick (the entry stays dirty).
    pub fn flush_dirty(&self) -> Vec<String> {
        self.flush_contexts(OwedSave::is_owed)
            .into_iter()
            .map(|(_, name)| name)
            .collect()
    }

    /// [`AppState::flush_dirty`] keyed for follow-up work: each flushed
    /// `context` as `(id, display name)`. The flusher's auto embedding
    /// refresh addresses the `context` by the id (refreshes look up by
    /// id, and a display name is neither an id nor unique) and logs the
    /// name. Unlike [`AppState::flush_dirty`], it leaves vectors alone
    /// whose last save failed within [`LOAD_FAILURE_RETRY`].
    pub(crate) fn flush_dirty_contexts(&self) -> Vec<(String, String)> {
        self.flush_contexts(OwedSave::is_due_again)
    }

    fn flush_contexts(&self, vectors_due: fn(&OwedSave) -> bool) -> Vec<(String, String)> {
        let mut flushed = Vec::new();
        let entries = self.snapshot();
        for entry in &entries {
            // The display name, for logs and metrics — read once here;
            // the files are addressed by `entry.id`, which no rename
            // can move mid-flush.
            let name = entry.inner.read().name.clone();
            self.flush_bm25(&name, entry);
            if self.flush_entry(&name, entry) {
                flushed.push((entry.id.clone(), name));
            } else {
                self.settle_owed_log_reset(&name, entry);
            }
        }
        for entry in &entries {
            self.settle_vector_saves(entry, vectors_due);
        }
        // After the images land: every caller of this (the flusher
        // tick, POST /flush, the shutdown sweep) is exactly when "the
        // sizes on disk changed" — refresh the per-context disk gauges
        // here (a no-op while nothing reads it — neither the gauges
        // nor a declared storage quota) so a scrape never has to.
        self.refresh_disk_usage();
        flushed
    }

    /// One entry's flush. Split out of [`AppState::flush_dirty`] so the
    /// delete-race regression test can drive the exact window a real
    /// flusher hits — snapshot taken before a delete, entry lock taken
    /// after it.
    ///
    /// The image's disk work runs with the entry UNLOCKED: serialize a
    /// consistent snapshot under the lock, stage it (write + fsync,
    /// the megabytes half) without the lock, then re-take the lock to
    /// publish. Readers and writers of the `context` proceed while the
    /// bytes land; before this, every flush stalled them for the whole
    /// write.
    pub(crate) fn flush_entry(&self, name: &str, entry: &Entry) -> bool {
        // Skip a clean entry without locking it (the flusher's one
        // sanctioned lock-free read of `dirty`).
        if !entry.dirty.load(Ordering::Relaxed) {
            return false;
        }
        let (bytes, stats, watermark, generation, staged_graph_revision) = {
            let mut guard = entry.inner.write();
            let inner = &mut *guard;
            // Claim the flush UNDER the lock. `flushing` gates concurrent
            // flushers (a tick against the shutdown flush) so the same
            // image is never staged twice, and — set before `dirty` is
            // cleared, both under this lock — it tells a racing eviction
            // "a flush of this entry is in flight, its bytes are not on
            // disk yet, persist me before dropping me." Clearing `dirty`
            // here (not out of the lock, as before) is what makes that
            // hand-off atomic: an evict that locks next sees `flushing`
            // set, never a bare "clean". A write that lands while we stage
            // re-sets `dirty`, so nothing is lost even with the WAL off,
            // where `wal_seq` does not move to flag the race.
            if entry.flushing.swap(true, Ordering::Relaxed) {
                self.0.metrics.record_flush_skipped();
                return false;
            }
            entry.dirty.store(false, Ordering::Relaxed);
            let watermark = inner.wal_seq.saturating_sub(1);
            // Cold has nothing to write; Deleted must write nothing —
            // that snapshot predates a delete and the files are gone
            // for good.
            let Slot::Hot(context) = &mut inner.slot else {
                entry.flushing.store(false, Ordering::Relaxed);
                return false;
            };
            // The image about to be written reflects everything logged
            // so far: bake that in as the watermark, and those WAL
            // records are replay-inert even if truncation below never
            // happens (crash, unwritable file — doesn't matter).
            context.set_applied_seq(watermark);
            let stats = ContextStats::of(context);
            (
                context.to_bytes(),
                stats,
                watermark,
                inner.image_generation,
                // Captured HERE, not at publish time: `graph_revision`
                // describes how many landed writes THESE BYTES reflect,
                // same as `watermark`/`stats` above. With the WAL on, a
                // write racing the stage-to-publish window is harmless —
                // its WAL record still replays on top of the (older)
                // published image next load, reconstructing content
                // that matches whatever revision the sidecar names. With
                // the WAL off there is no such record: publishing a
                // LIVE (post-race) revision next to a STAGED (pre-race)
                // image would claim a write the image does not hold,
                // and nothing ever floors it back down (`ensure_hot`
                // only floors graph_revision UP to the replay watermark,
                // never down to it) — permanently overstating content
                // that a crash right after would actually lose.
                inner.graph_revision,
            )
        };

        let stem = entry.id.as_str();
        let image = image_path(&self.0.data_dir, stem);
        let staged = match stage_bytes(&image, &bytes, false) {
            Ok(staged) => staged,
            Err(error) => {
                tracing::warn!("flush of context '{name}' failed (will retry): {error}");
                // Recorded under the entry lock and only while the entry
                // still exists: a delete that tombstoned it mid-stage has
                // already cleared its id from the failing set (see
                // `AppState::delete`), and must not see it re-added.
                //
                // `flushing` stays claimed until the failure is recorded,
                // and `dirty` is re-set only then: released earlier, a
                // second flush could claim `dirty`, publish, and record
                // its success before this stale failure lands on top of
                // it — with `dirty` already consumed, no later tick would
                // flush again to clear `/health`.
                if let Some(_guard) = entry.lock_unless_deleted() {
                    entry.dirty.store(true, Ordering::Relaxed);
                    self.0.metrics.record_flush(&entry.id, false);
                }
                entry.flushing.store(false, Ordering::Relaxed);
                return false;
            }
        };

        hit_flush_staged_checkpoint();

        // Publication goes back under the lock: files for a name are
        // only ever created while holding its entry lock — the
        // tombstone invariant — so a delete that won the race while we
        // were staging must find us backing off, not recreating.
        let Some(mut guard) = entry.lock_unless_deleted() else {
            let _ = remove_persisted_file(&staged);
            entry.flushing.store(false, Ordering::Relaxed);
            self.0.metrics.record_flush_skipped();
            return false;
        };
        let inner = &mut *guard;
        // An eviction cooled us to Cold while we staged. Seeing `flushing`
        // it persisted this entry itself, so our staged snapshot is at
        // best a duplicate of what it wrote and, if a write beat the
        // evict, a step behind — publishing it would regress the image.
        // Drop the staged bytes and leave `dirty` as the evict (and any
        // racing write) left it. A compaction that swapped `slot` for a
        // fresh `Context` while we staged is the same story with the
        // variant unchanged — Hot in, Hot out — so `image_generation` is
        // what catches it: publishing our snapshot now would overwrite
        // the compacted image with the pre-compaction one it just
        // replaced, and stamp the entry's stats back to match. An
        // eviction that reloaded Hot again is the same story once more:
        // it bumps `image_generation` on its way to Cold specifically so
        // this catches that case too, the same as compaction's. Either
        // way, backing off here costs nothing — the next tick flushes
        // the current image instead.
        if !matches!(inner.slot, Slot::Hot(_)) || inner.image_generation != generation {
            let _ = remove_persisted_file(&staged);
            entry.flushing.store(false, Ordering::Relaxed);
            self.0.metrics.record_flush_skipped();
            return false;
        }
        // Claim the usage flag before snapshotting: an increment racing
        // this write either lands in the snapshot or re-marks the flag —
        // never both lost. (Advisory counters; a failed write re-marks.)
        entry.usage_dirty.store(false, Ordering::Relaxed);
        // Sidecar before image, same as `save_files`: `scan_data_dir` keys
        // existence on the image, so it must land LAST. A crash between
        // the two leaves the sidecar ahead of the image it describes —
        // Cold reporting briefly over-states this entry rather than
        // under-stating it, which errs toward a maintenance sweep
        // re-checking a context that turns out not to need it yet, never
        // toward skipping one that does. Publishing the image first (the
        // old order) risked exactly that skip, since the sidecar would
        // instead lag the image until the next successful flush.
        let outcome = write_meta(
            &self.0.data_dir,
            stem,
            // The publication-time name, not a staging-time capture: a
            // rename that landed while the image staged owns the
            // sidecar's name field, and this write must not regress it.
            &inner.name,
            &inner.meta,
            &stats,
            &entry.usage.snapshot(),
            // `passages`/`config` snapshot NOW, under the publication
            // lock, not at staging: neither lives in the image bytes
            // (passages are their own store; config is re-applied on
            // every load, never baked in) so a counter that moved while
            // the image staged is exactly the sidecar-ahead-of-image
            // posture the write order already tolerates. `graph`,
            // unlike those two, IS a claim about the image's own
            // content — so it comes from the staging-time snapshot
            // (`staged_graph_revision`), not a fresh read here; see the
            // staging block's comment for why publishing a live value
            // instead would overstate content the WAL cannot cover.
            entry.revision_snapshot_with_graph(inner, staged_graph_revision),
            inner.schema_digest.as_deref(),
        )
        .and_then(|()| commit_staged(&staged, &image));
        let published = match outcome {
            Ok(()) => {
                inner.stats = stats;
                // The staged capture, not the live value: these are
                // the bytes that just became the image.
                inner.published_graph_revision = staged_graph_revision;
                inner.publish_unsynced = false;
                self.0.metrics.record_flush(&entry.id, true);
                // `dirty` stays as claimed: clear (nothing raced) means the
                // image is current; a racing write re-set it and will
                // re-flush. Truncation is sound only when the image covers
                // the whole log — a write that landed mid-stage sits past
                // our watermark and its records must survive.
                if inner.wal_seq.saturating_sub(1) == watermark {
                    self.truncate_wal(name, entry, inner);
                }
                true
            }
            Err(error) => {
                tracing::warn!("flush of context '{name}' failed (will retry): {error}");
                let _ = remove_persisted_file(&staged);
                entry.dirty.store(true, Ordering::Relaxed);
                entry.usage_dirty.store(true, Ordering::Relaxed);
                self.0.metrics.record_flush(&entry.id, false);
                false
            }
        };
        entry.flushing.store(false, Ordering::Relaxed);
        published
    }

    /// Truncates a `context`'s log once an image covering everything in
    /// it has published. Failure is harmless — the image's watermark
    /// already makes the logged records replay-inert — so it warns and
    /// leaves the reset owed: later flushes try again, whether or not
    /// the `context` is written to, for as long as the image on disk is
    /// the one that covers the log.
    ///
    /// With replication on, the reset additionally waits (by skipping,
    /// never by blocking) until the shipper has read the records it is
    /// about to discard: the retained tail is replay-inert either way,
    /// so deferring costs nothing but bytes, while resetting under the
    /// shipper's feet forces it through the series-restart path — a
    /// whole-image upload instead of a few log records. Bounded by the
    /// shipper's own deferral budget, so a dead bucket can never walk
    /// this log into its cap.
    ///
    /// The image's new size goes on the entry's books before the log's
    /// bytes come off them, all under the caller's entry lock, so a
    /// storage-quota check never finds the content in neither. When
    /// that size cannot be read, the log stays until the next image is
    /// saved.
    pub(super) fn truncate_wal(&self, name: &str, entry: &Entry, inner: &mut EntryInner) {
        inner.log_reset_owed = if self.reset_saved_log(name, entry, inner) {
            None
        } else {
            self.image_signature(entry).map(|saved_image| LogResetOwed {
                saved_seq: inner.last_logged_seq(),
                saved_image,
            })
        };
    }

    fn image_signature(&self, entry: &Entry) -> Option<crate::ship::FileSig> {
        fs::metadata(image_path(&self.0.data_dir, &entry.id))
            .ok()
            .map(|image| crate::ship::FileSig::of(&image))
    }

    fn reset_saved_log(&self, name: &str, entry: &Entry, inner: &mut EntryInner) -> bool {
        let path = wal_path(&self.0.data_dir, &entry.id);
        if self.shipping_defers_the_reset_up_to(inner.last_logged_seq(), entry, inner) {
            return false;
        }
        if !self.refresh_entry_disk_usage(name, entry) {
            return false;
        }
        match wal::reset(&path) {
            Ok(()) => {
                inner.wal_bytes = 0;
                true
            }
            Err(error) => {
                // `reset` may have shrunk the file and failed only its
                // sync: count what is there, not what was.
                inner.wal_bytes = wal::restat_len(&path, inner.wal_bytes);
                tracing::warn!("WAL for '{name}' not truncated (harmless): {error}");
                false
            }
        }
    }

    fn settle_owed_log_reset(&self, name: &str, entry: &Entry) {
        let Some(inner) = entry.upgradable_unless_deleted() else {
            return;
        };
        let Some(owed) = inner.log_reset_owed else {
            return;
        };
        if entry.flush_is_owed_or_in_flight()
            || inner.load_failure.is_some()
            || inner.last_logged_seq() > owed.saved_seq
            || self.shipping_defers_the_reset_up_to(inner.last_logged_seq(), entry, &inner)
            || self.image_signature(entry) != Some(owed.saved_image)
        {
            return;
        }
        let mut inner = parking_lot::RwLockUpgradableReadGuard::upgrade(inner);
        self.truncate_wal(name, entry, &mut inner);
    }

    fn shipping_defers_the_reset_up_to(
        &self,
        watermark: u64,
        entry: &Entry,
        inner: &EntryInner,
    ) -> bool {
        self.0.ship_progress.as_ref().is_some_and(|progress| {
            !progress.allows_reset(
                &wal_path(&self.0.data_dir, &entry.id),
                entry.incarnation,
                watermark,
                inner.wal_bytes,
            )
        })
    }
}

impl AppState {
    /// The used-vs-ceiling read behind every storage-quota gate: the
    /// `context`'s whole on-disk family, summed the same way the
    /// `taguru_context_disk_bytes` gauges sum it — flush-refreshed
    /// snapshot lanes (image, passages, sidecars) plus the live WAL
    /// lanes — so enforcement and observability can never disagree
    /// about what "used" means. `Some((used, ceiling))` when the
    /// `context` is AT or over a declared ceiling: at, because a line
    /// the next write would cross is a line that no longer admits
    /// growth (the WAL cap compares the same way). Content growth
    /// lands in the live lanes, and moves into the image or the passage
    /// snapshot only together with that lane's own size, so a burst
    /// inside one flush interval cannot outrun this check; the sidecar
    /// lane lags at most one flush interval.
    ///
    /// The five-lane sum below and
    /// [`crate::metrics::ContextGaugeRow::disk_total_bytes`] are the
    /// same total computed twice from two different operand types
    /// (this function's `ContextDiskUsage` plus the two live WAL
    /// fields, vs. `ContextGaugeRow`'s own five fields) — see
    /// `ContextDiskUsage`'s doc for why that duplication is not
    /// folded into one helper.
    pub(super) fn storage_quota_excess(
        &self,
        inner: &EntryInner,
        entry: &Entry,
    ) -> Option<(u64, u64)> {
        // `TAGURU_CONTEXT_QUOTAS` keys on context ids (#966); the
        // entry's id never moves, so no lock is needed to read it.
        let ceiling = self
            .0
            .context_quotas
            .get(entry.id.as_str())?
            .storage_bytes?;
        let passages = entry.passages_disk_bytes(inner.passages_wal_bytes);
        let disk = *entry.disk.lock();
        let used = disk.image_bytes
            + passages.snapshot
            + disk.sidecar_bytes
            + inner.wal_bytes
            + passages.log;
        (used >= ceiling).then_some((used, ceiling))
    }

    /// Puts a lazily hydrated family's sizes on the entry's books before
    /// a storage-quota gate reads them: registration and the boot sweep
    /// both measured a disk the family was not on yet. Fetches the
    /// family if nothing has — the write behind the gate needs it
    /// anyway. A failed fetch quarantines both load lanes, so that write
    /// is refused at its own load: were it to fetch again and succeed,
    /// it would land past a gate that read zeros.
    ///
    /// Call with no entry lock held: this takes the write lock.
    fn count_hydrated_family(&self, entry: &Entry) {
        let Some(hydrator) = &self.0.hydrator else {
            return;
        };
        let has_ceiling = self
            .0
            .context_quotas
            .get(entry.id.as_str())
            .is_some_and(|quota| quota.storage_bytes.is_some());
        if !has_ceiling || entry.hydrated_family_counted.load(Ordering::Relaxed) {
            return;
        }
        // Skip the fetch only when every write is refused at its load
        // already; one lane's quarantine does not stop the other's.
        let graph_quarantined = match entry.read_unless_deleted() {
            Some(inner) => {
                matches!(&inner.load_failure, Some((failed_at, _)) if still_quarantined(failed_at))
            }
            None => return,
        };
        let passages_quarantined = matches!(
            &*entry.passages_load_failure.lock(),
            Some((failed_at, _)) if still_quarantined(failed_at)
        );
        if graph_quarantined && passages_quarantined {
            return;
        }
        let (fetched, mut inner) = loop {
            let fetched = hydrator.ensure_context(&entry.id);
            let Some(inner) = entry.lock_unless_deleted() else {
                return;
            };
            let was_taken_over_since = fetched
                .as_ref()
                .is_err_and(crate::hydrate::is_waiting_for_the_registry)
                && !hydrator.awaits_the_registry(&entry.id);
            if !was_taken_over_since {
                break (fetched, inner);
            }
        };
        // Another caller's retry may have fetched the family while this one
        // waited for the lock: the failure is stale then. Recording it would
        // refuse passages that are on disk, and would not stop a graph write
        // at all, since a hot slot never consults its load failure.
        if let Err(error) = fetched
            && !hydrator.is_settled(&entry.id)
        {
            self.0.metrics.record_cache_load(false);
            let refusal = format!("context '{}' hydration failed: {error}", entry.id);
            let now = std::time::Instant::now();
            inner.load_failure = Some((now, refusal.clone()));
            *entry.passages_load_failure.lock() = Some((now, refusal));
            return;
        }
        let dir = &self.0.data_dir;
        inner.wal_bytes = wal::restat_len(&wal_path(dir, &entry.id), inner.wal_bytes);
        inner.passages_wal_bytes =
            wal::restat_len(&passages_wal_path(dir, &entry.id), inner.passages_wal_bytes);
        if self.refresh_entry_disk_usage(&inner.name, entry) {
            entry.hydrated_family_counted.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn prepare_storage_quota_gate(&self, entry: &Arc<Entry>) {
        self.count_hydrated_family(entry);
        self.empty_leftover_log_over_storage_quota(entry);
        self.compact_passages_over_storage_quota(entry);
    }

    fn compact_passages_over_storage_quota(&self, entry: &Arc<Entry>) {
        let passage_log_is_over_quota = entry.read_unless_deleted().is_some_and(|inner| {
            entry.passages_disk_bytes(inner.passages_wal_bytes).log > 0
                && self.storage_quota_excess(&inner, entry).is_some()
        });
        if !passage_log_is_over_quota {
            return;
        }
        self.budgeted_entry_use(entry, |entry| {
            let _fence = entry.read_unless_deleted()?;
            self.entry_passages(entry, &entry.id)
                .ok()
                .map(|store| store.compact_pending_log())
        });
    }

    fn empty_leftover_log_over_storage_quota(&self, entry: &Entry) {
        let is_leftover_over_quota = |inner: &EntryInner| {
            inner.wal_bytes > 0
                && !entry.flush_is_owed_or_in_flight()
                && self.storage_quota_excess(inner, entry).is_some()
        };
        if !entry
            .read_unless_deleted()
            .is_some_and(|inner| is_leftover_over_quota(&inner))
        {
            return;
        }
        let Some(mut inner) = entry.lock_unless_deleted() else {
            return;
        };
        if !is_leftover_over_quota(&inner) {
            return;
        }
        const FIRST_RECORD: u64 = 1;
        if self.shipping_defers_the_reset_up_to(FIRST_RECORD, entry, &inner) {
            return;
        }
        let loaded = ensure_hot(
            &self.0.data_dir,
            &entry.id,
            &mut inner,
            &self.0.metrics,
            self.0.hydrator.as_deref(),
        );
        if loaded.is_err() {
            return;
        }
        self.recount_entry(&mut inner);
        if !self.shipping_defers_the_reset_up_to(inner.last_logged_seq(), entry, &inner) {
            self.empty_log_of_clean_entry(entry, &mut inner);
        }
        drop(inner);
        self.touch(entry);
        self.enforce_budget(&entry.id);
    }

    /// [`Self::storage_quota_excess`] for a caller holding no entry
    /// lock — `ingest::apply_batch`'s whole-batch admission. `None` for
    /// an unknown `context` too: creation is never quota-gated (a
    /// declared name may not exist yet), and a `context` the batch is
    /// about to create holds nothing yet to be over a ceiling with.
    pub fn storage_quota_refusal(&self, id: &str) -> Option<(u64, u64)> {
        let entry = self.lookup_id(id)?;
        self.prepare_storage_quota_gate(&entry);
        let inner = entry.read_unless_deleted()?;
        self.storage_quota_excess(&inner, &entry)
    }

    /// The write path of the HTTP mutators: stage the whole batch in
    /// the `context`'s WAL — one fsync, `group` commit at exactly the
    /// granularity the API already locks at — and only then run
    /// `operate` to apply it. An append that cannot be made durable
    /// refuses the write outright ([`AccessError::Unpersisted`],
    /// nothing applied): the client must never hold an acknowledgment
    /// the disk cannot replay. With the WAL disabled the staging step
    /// is skipped and durability falls back to the flush interval.
    /// `operate` may apply fewer than `ops.len()` — `apply_in_order`
    /// stops at the first rejection, but the WAL above was already
    /// appended in full (durability can't wait on a result it doesn't
    /// have yet). Left alone, the untried tail would sit on disk
    /// looking exactly like an applied record: `ensure_hot`'s replay
    /// (`replay_op`) continues past a rejection where the live path
    /// stopped at the first one, so that tail would be tried
    /// independently — and could succeed — next time this `context`
    /// goes cold. `applied` reports how many ops actually landed so
    /// the excess can be trimmed back out before this returns.
    pub(crate) fn logged_write<T>(
        &self,
        id: &str,
        ops: &[WalOp],
        operate: impl FnOnce(&mut Context) -> T,
        applied: impl FnOnce(&T) -> usize,
    ) -> Result<T, AccessError> {
        self.logged_write_under(id, ops, QuotaGate::Check, operate, applied)
    }

    /// [`Self::logged_write`] with the storage-quota gate chosen by the
    /// caller: [`QuotaGate::Admitted`] skips it for a batch already
    /// admitted whole.
    pub(crate) fn logged_write_under<T>(
        &self,
        id: &str,
        ops: &[WalOp],
        gate: QuotaGate,
        operate: impl FnOnce(&mut Context) -> T,
        applied: impl FnOnce(&T) -> usize,
    ) -> Result<T, AccessError> {
        self.logged_write_announced_by(id, ops, gate, Announcer::Write, operate, applied)
    }

    pub(crate) fn logged_write_announced_by<T>(
        &self,
        id: &str,
        ops: &[WalOp],
        gate: QuotaGate,
        announcer: Announcer,
        operate: impl FnOnce(&mut Context) -> T,
        applied: impl FnOnce(&T) -> usize,
    ) -> Result<T, AccessError> {
        let entry = self.resolved_id(id)?;
        if gate == QuotaGate::Check && ops.iter().any(WalOp::grows) {
            self.prepare_storage_quota_gate(&entry);
        }
        let mut wal_behind = false;
        let result = 'write: {
            // Same tombstone rule as with_hot: a delete that beat us to
            // this lock owns the name — appending here would recreate
            // the WAL file it just removed.
            let mut inner = entry.lock_unless_deleted().ok_or(AccessError::NotFound)?;
            ensure_hot(
                &self.0.data_dir,
                &entry.id,
                &mut inner,
                &self.0.metrics,
                self.0.hydrator.as_deref(),
            )
            .map_err(AccessError::Load)?;
            // Count the promotion NOW, before the quota, WAL-cap, and
            // append-failure early returns below. A Cold→Hot load just added
            // this context's footprint to resident memory; a refusal that
            // returns without counting it leaves the resident estimate short,
            // so the budget sweep never reclaims those bytes. recount_entry is
            // absolute, so the post-`operate` recount below just refreshes this.
            self.recount_entry(&mut inner);
            // A compacted image whose rename may not survive power loss
            // (see `EntryInner::publish_unsynced`): no write is admitted
            // against a graph the disk may not keep, until the flusher
            // re-publishes it durably.
            if inner.publish_unsynced {
                break 'write Err(AccessError::Unpersisted(
                    "the compacted image is published but not yet durable (its directory \
                     fsync failed twice); writes resume once the next flush lands it — check \
                     the disk and the server log"
                        .to_string(),
                ));
            }
            // The policy ceiling, ahead of the failure backstop below and
            // WAL on or off: only batches that GROW the context are gated —
            // a retract/unalias batch always passes, because shrinking is
            // how a `context` gets back under (the passage store's own cap
            // draws the same line). If both this and the WAL cap hold, the
            // refusal names the quota; the failing flush behind the cap is
            // already warned about from the flusher itself every tick.
            if gate == QuotaGate::Check
                && ops.iter().any(WalOp::grows)
                && let Some((used, ceiling)) = self.storage_quota_excess(&inner, &entry)
            {
                self.0.metrics.record_storage_quota_refusal();
                break 'write Err(AccessError::QuotaExceeded(storage_quota_message(
                    &inner.name,
                    &entry.id,
                    used,
                    ceiling,
                )));
            }
            if !ops.is_empty()
                && let Err(error) = self.record_unshipped_write()
            {
                break 'write Err(AccessError::Unpersisted(error.to_string()));
            }
            let first_seq = inner.wal_seq;
            let mut staged = None;
            if self.0.wal_enabled {
                // Backstop against unbounded growth: the log only
                // truncates after a successful image save, so a
                // persistently failing flush would grow it forever.
                // Past the cap, refuse writes — loudly — instead.
                if self.wal_is_at_its_cap(&inner) {
                    self.empty_log_of_clean_entry(&entry, &mut inner);
                }
                if self.wal_is_at_its_cap(&inner) {
                    tracing::warn!(
                        context = %id,
                        wal_bytes = inner.wal_bytes,
                        cap = self.0.wal_max_bytes,
                        "WAL over its cap with the image failing to flush; write refused"
                    );
                    break 'write Err(AccessError::Unpersisted(format!(
                        "the write-ahead log is at {} bytes (cap {}): the image has been \
                         failing to flush — check disk space and the server log",
                        inner.wal_bytes, self.0.wal_max_bytes
                    )));
                }
                let path = wal_path(&self.0.data_dir, &entry.id);
                let len_before = inner.wal_bytes;
                match wal::append_batch(&path, inner.wal_seq, ops) {
                    Ok(appended) => {
                        self.0.metrics.record_wal_append(true);
                        inner.wal_bytes += appended;
                        inner.wal_seq += ops.len() as u64;
                    }
                    Err(error) => {
                        // The client sees the refusal; the operator
                        // must too — the core durability promise just
                        // failed to engage.
                        self.0.metrics.record_wal_append(false);
                        tracing::warn!(context = %id, %error, "WAL append failed; write refused");
                        // A failed append may still have leaked complete
                        // bytes (write landed, sync then failed, rollback
                        // failed too). Memory is untouched — `operate` never
                        // ran — so retry the rollback here: rewind the log
                        // to its pre-append length, an O(1) truncate. A
                        // missing file leaked nothing (the append failed
                        // before creating it). Only if the retry ALSO
                        // fails take the same medicine as the partial-apply
                        // failures below — flush the image now (out of this
                        // lock), whose own truncation carries off the
                        // leaked tail. Waiting for the periodic flusher
                        // instead would leave a crash window in which the
                        // leaked record replays as if it had been
                        // acknowledged. (`replay` de-dupes by seq as the
                        // last line of defense.)
                        match wal::truncate_to(&path, len_before) {
                            Ok(()) => {}
                            Err(truncate_error)
                                if truncate_error.kind() == io::ErrorKind::NotFound => {}
                            Err(truncate_error) => {
                                tracing::warn!(
                                    context = %id, error = %truncate_error,
                                    "WAL rollback after a failed append also failed; \
                                     flushing the image now to retire any leaked tail"
                                );
                                inner.wal_bytes = wal::restat_len(&path, inner.wal_bytes);
                                entry.dirty.store(true, Ordering::Relaxed);
                                wal_behind = true;
                            }
                        }
                        break 'write Err(AccessError::Unpersisted(error.to_string()));
                    }
                }
                staged = Some((path, len_before));
            }
            let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                operate(hot_context_mut(&mut inner))
            })) {
                Ok(result) => result,
                Err(payload) => {
                    // The WAL append above already landed, but `operate`
                    // panicked before the in-memory apply it durably
                    // promises could finish, and before `dirty` below
                    // could cover it. Left Hot, this half-mutated
                    // Context would keep serving reads and accepting
                    // further writes forever — parking_lot doesn't
                    // poison. Forcing the slot back to Cold makes the
                    // next access rebuild Hot from the image plus a
                    // full WAL replay instead, which reapplies the very
                    // op that just panicked through the same validated
                    // path replay always uses. recount_entry reflects
                    // the entry's now-zero resident footprint right
                    // away, matching the promotion it counted above.
                    inner.slot = Slot::Cold;
                    self.recount_entry(&mut inner);
                    std::panic::resume_unwind(payload);
                }
            };
            entry.dirty.store(true, Ordering::Relaxed);
            self.recount_entry(&mut inner);
            // The graph revision counts what APPLIED, in both WAL
            // modes — `wal_seq` cannot carry this: it does not move at
            // all with the WAL disabled, and the partial-apply
            // bookkeeping below rolls it back in states where the
            // applied prefix stands in memory regardless. Clamped once,
            // here: every use below (`graph_revision`, the change-feed
            // slice, the `landed < ops.len()` re-append branch) must
            // agree on the same value, and `applied` is a caller-
            // supplied closure with no contract capping it at
            // `ops.len()`.
            let landed = applied(&result).min(ops.len());
            inner.graph_revision += landed as u64;
            // The change feed records the same applied prefix the
            // revision just counted — never the refused tail (#422).
            // Inside `inner` so a concurrent reader can never observe
            // the revision moved but the feed silent, unless the caller
            // announces the write itself (`Announcer::Caller`), which
            // leaves every event of the batch to it.
            if announcer == Announcer::Write {
                entry
                    .changes
                    .lock()
                    .extend(crate::registry::changes::events_of_ops(&ops[..landed]));
            }

            if let Some((path, len_before)) = staged
                && landed < ops.len()
            {
                match wal::truncate_to(&path, len_before) {
                    // `landed == 0` is not special-cased here:
                    // `wal::append_batch`'s own empty-batch short
                    // circuit (`wal.rs`) already returns `Ok(0)`
                    // before any I/O, which lands `inner.wal_bytes`/
                    // `wal_seq` at exactly `len_before`/`first_seq` —
                    // the same values a dedicated `landed == 0` arm
                    // would set by hand. A separate guard here would
                    // be redundant, not just untested.
                    Ok(()) => match wal::append_batch(&path, first_seq, &ops[..landed]) {
                        Ok(appended) => {
                            inner.wal_bytes = len_before + appended;
                            inner.wal_seq = first_seq + landed as u64;
                        }
                        Err(error) => {
                            // The applied prefix already happened
                            // in memory and will not be undone —
                            // and the truncate above already threw
                            // its records off the disk, so the
                            // caller now holds an acknowledgment
                            // the log cannot replay. Flush the
                            // image below (out of this lock) to
                            // close that crash window now rather
                            // than waiting out the flush interval.
                            tracing::warn!(
                                context = %id, %error,
                                "WAL re-append after a partial apply failed; \
                                 flushing the image now to re-cover memory"
                            );
                            inner.wal_bytes = wal::restat_len(&path, len_before);
                            inner.wal_seq = first_seq;
                            wal_behind = true;
                        }
                    },
                    Err(error) => {
                        // The untried tail is still on disk looking
                        // exactly like applied records, and replay
                        // does not stop where the live apply did —
                        // left until the next flush tick, a crash
                        // would apply ops the caller was just told
                        // failed. Same medicine as the re-append
                        // failure above: flush the image now (out
                        // of this lock). Its watermark covers the
                        // whole batch's seqs, so the tail becomes
                        // replay-inert even if the log keeps
                        // refusing to shrink. Bookkeeping follows
                        // the file: the truncate may have landed
                        // and failed only its sync, and a count
                        // left ahead of the file would send the
                        // next rewind into the middle of a record.
                        tracing::warn!(
                            context = %id, %error,
                            "WAL truncate after a partial apply failed; \
                             flushing the image now to retire the untried tail"
                        );
                        inner.wal_bytes = wal::restat_len(&path, inner.wal_bytes);
                        wal_behind = true;
                    }
                }
            }

            Ok(result)
        };
        // The two states `logged_write` must never return in: ops the
        // caller is being told succeeded, present in memory only (the
        // trimmed log no longer holds them and a crash before the next
        // flush would silently lose them) — or ops the caller is being
        // told FAILED, leaked into the log by a failed append (a crash
        // would replay them as if acknowledged). An immediate image flush
        // restores the "acknowledged means replayable" contract. It can
        // come back false two ways: a real I/O failure (already logged
        // and counted by `record_flush`, which is what /health reads) or
        // a silent no-op racing a flush already in flight (claimed
        // `flushing` first) — that path never touches `record_flush`, so
        // /health stays green even though this write is, for the moment,
        // relying on the periodic flusher rather than the WAL to survive
        // a crash (this `tracing::warn!` is the loud signal for exactly
        // that window; `record_flush_skipped` inside `flush_entry`
        // itself is the quieter, always-on counter for the same no-op
        // outside this narrow post-write-recovery path). `dirty` is
        // already set (unconditionally, above) either way, so the next
        // tick still retries it — but a crash in that window would
        // replay a WAL that no longer matches memory, so the gap is
        // worth its own loud signal rather than blending into an
        // ordinary retry.
        if wal_behind {
            warn_if_recovery_flush_missed(id, self.flush_entry(id, &entry));
        }
        self.touch(&entry);
        self.enforce_budget(&entry.id);
        result
    }

    /// Evicts least-recently-used, unpinned, hot `contexts` until their
    /// resident estimate fits the budget. `except` (the `context` just
    /// used) is never evicted, so a single oversized `context` cannot
    /// thrash. Dirty `contexts` are persisted before eviction; if that
    /// save fails they stay resident rather than losing writes. When
    /// `except` alone is bigger than the whole budget — or an eligible
    /// dirty candidate's save keeps failing and it stays resident —
    /// eviction runs out of candidates before the estimate ever fits:
    /// the sweep marks itself saturated for that `except` (see the gate
    /// comment below) rather than spinning, and a later call with a
    /// different `except` still evicts promptly.
    pub(crate) fn enforce_budget(&self, except: &str) {
        // Cheap gate in front of the O(contexts) sweep below, off
        // [`BUDGET_SWEEP_PERIOD`]'s forced-sweep beat: skip it when
        // EITHER the atomic estimate (its graph term kept exact by
        // per-entry recounts, cache loads charged by
        // [`Self::budgeted_cache_use`]) already fits the budget, OR the sweep is
        // known-saturated FOR THIS SAME `except` — set at the bottom
        // of this function when a sweep ran out of evictable
        // candidates while still over budget (a context bigger than
        // the whole cache alone, or one whose save keeps failing). The
        // `except`-name check matters: saturation is specific to
        // whichever context the sweep just had to protect, and a
        // DIFFERENT `except` on the very next call can trivially evict
        // what this one couldn't — an ordinary "just wrote to a
        // context bigger than the whole budget, then read a different
        // one" must still evict promptly, not wait out a
        // `BUDGET_SWEEP_PERIOD`-operation staleness window meant for a
        // genuinely stuck situation. The two checks are separate
        // `if`s, not one boolean expression, so the first can self-heal
        // a stale `budget_saturated` (from THIS or an earlier `except`)
        // the moment the estimate alone reports under budget — a
        // residency change outside this function's own sweep (e.g.
        // `evict_entry` called directly) can bring the estimate back
        // down without ever re-running the loop below that would
        // otherwise be the only place clearing the flag. Both mutex
        // locks behind `budget_saturated_except` only run once
        // `budget_saturated` is already true (short-circuited), so the
        // ordinary fast path stays lock-free atomic loads throughout.
        // Residency no `budgeted_cache_use` charged (gloss vectors, a
        // resident BM25 index's growth, what an embedding refresh, an
        // export or a compaction loads) is NOT tracked between sweeps either,
        // so every `BUDGET_SWEEP_PERIOD`th operation forces a real
        // sweep regardless of either arm — its reconciling store below
        // bounds any staleness or drift (estimate, or saturation) at
        // `BUDGET_SWEEP_PERIOD` operations. Before this gate the full
        // sweep (snapshot, five lock acquisitions per context) ran on
        // every request.
        let ops = self.0.budget_ops.fetch_add(1, Ordering::Relaxed);
        let budget = i64::try_from(self.0.cache_bytes).unwrap_or(i64::MAX);
        if !ops.is_multiple_of(BUDGET_SWEEP_PERIOD) {
            if self.0.resident_estimate.load(Ordering::Relaxed) <= budget {
                // The estimate alone already says the fleet fits —
                // true regardless of `except`, so any saturation this
                // (or an earlier) call recorded no longer applies to
                // ANY caller. Self-heal it now instead of waiting for
                // the next forced sweep: cheap, since the lock only
                // runs when `swap` finds something to clear.
                if self.0.budget_saturated.swap(false, Ordering::Relaxed) {
                    *self.0.budget_saturated_except.lock() = None;
                }
                return;
            }
            if self.0.budget_saturated.load(Ordering::Relaxed)
                && self.0.budget_saturated_except.lock().as_deref() == Some(except)
            {
                return;
            }
        }

        let mut candidates: Vec<(bool, u64, usize, String, Arc<Entry>)> = Vec::new();
        let mut total = 0usize;
        for entry in self.snapshot() {
            let inner = entry.inner.read();
            if inner.meta.pinned {
                continue;
            }
            let resident = match &inner.slot {
                Slot::Hot(context) => context.footprint(),
                // A deleted entry holds nothing: the tombstone dropped
                // the graph and the delete cleared the vectors.
                Slot::Cold | Slot::Deleted => 0,
            };
            let name = inner.name.clone();
            drop(inner);
            // Cached vector stores, resident passages, the BM25 index,
            // and paragraph vectors count too — a cold entry can hold
            // plenty of each.
            let bytes = resident + entry.cache_footprint();
            if bytes == 0 {
                continue;
            }
            // Strictly over its declared cache ceiling (issue #136):
            // evicted before any compliant candidate below, however
            // recently touched. The ceiling reorders who goes first
            // under pressure; it reserves nothing while there is slack.
            let over_ceiling = self
                .0
                .context_quotas
                .get(entry.id.as_str())
                .and_then(|quota| quota.cache_bytes)
                .is_some_and(|ceiling| bytes as u64 > ceiling);
            total += bytes;
            candidates.push((
                over_ceiling,
                entry.last_touch.load(Ordering::Relaxed),
                bytes,
                name,
                entry,
            ));
        }
        // Reconcile the gate with measured reality — vectors included,
        // and any drift folded away.
        self.0
            .resident_estimate
            .store(i64::try_from(total).unwrap_or(i64::MAX), Ordering::Relaxed);
        if total <= self.0.cache_bytes {
            self.0.budget_saturated.store(false, Ordering::Relaxed);
            *self.0.budget_saturated_except.lock() = None;
            return;
        }

        // Over-ceiling first (their damage to the rest is what the
        // ceiling bounds), least recently used within each half.
        candidates.sort_unstable_by_key(|&(over, touch, ..)| (std::cmp::Reverse(over), touch));
        for (_, _, bytes, name, entry) in candidates {
            if total <= self.0.cache_bytes {
                break;
            }
            if entry.id == except {
                continue;
            }
            if self.evict_entry(&name, &entry) {
                total =
                    total.saturating_sub(bytes.saturating_sub(entry.unsaved_vectors_footprint()));
            }
        }
        self.0
            .resident_estimate
            .store(i64::try_from(total).unwrap_or(i64::MAX), Ordering::Relaxed);
        // Every candidate has now been through the loop: if the total
        // is still over, nothing left in THIS sweep (with THIS
        // `except`) can bring it down — set the flag, keyed to
        // `except`, so the cheap gate above stops re-deriving the same
        // stuck conclusion on every call for the same `except`, while
        // still giving any other `except` its own immediate sweep.
        let saturated = total > self.0.cache_bytes;
        self.0.budget_saturated.store(saturated, Ordering::Relaxed);
        *self.0.budget_saturated_except.lock() = saturated.then(|| except.to_string());
    }

    pub(crate) fn budgeted_cache_use<R>(
        &self,
        id: &str,
        cache_use: impl FnOnce(&Arc<Entry>) -> Option<R>,
    ) -> Option<R> {
        self.budgeted_entry_use(&self.lookup_id(id)?, cache_use)
    }

    pub(super) fn budgeted_entry_use<R>(
        &self,
        entry: &Arc<Entry>,
        cache_use: impl FnOnce(&Arc<Entry>) -> Option<R>,
    ) -> Option<R> {
        let before = entry.cache_residency();
        let outcome = cache_use(entry);
        let Some(gained) = entry.cache_bytes_gained_since(&before) else {
            return outcome;
        };
        self.touch(entry);
        if let Some(gained) = std::num::NonZeroUsize::new(gained)
            && !entry.inner.read().meta.pinned
        {
            self.0
                .resident_estimate
                .fetch_add(gained.get() as i64, Ordering::Relaxed);
        }
        self.enforce_budget(&entry.id);
        outcome
    }

    /// Test-only window into [`Self::enforce_budget`]'s saturation
    /// flag (#562 item 2).
    #[cfg(test)]
    pub(crate) fn budget_saturated(&self) -> bool {
        self.0.budget_saturated.load(Ordering::Relaxed)
    }

    fn save_hot_image(&self, name: &str, entry: &Entry, inner: &mut EntryInner) -> io::Result<()> {
        let watermark = inner.wal_seq.saturating_sub(1);
        hot_context_mut(inner).set_applied_seq(watermark);
        let stats = ContextStats::of(hot_context(inner));
        save_files(
            &self.0.data_dir,
            &entry.id,
            &inner.name,
            &inner.meta,
            &stats,
            &entry.usage.snapshot(),
            entry.revision_snapshot(inner),
            inner.schema_digest.as_deref(),
            hot_context(inner),
        )?;
        inner.stats = stats;
        inner.published_graph_revision = inner.graph_revision;
        inner.publish_unsynced = false;
        entry.dirty.store(false, Ordering::Relaxed);
        self.truncate_wal(name, entry, inner);
        Ok(())
    }

    fn wal_is_at_its_cap(&self, inner: &EntryInner) -> bool {
        self.0.wal_max_bytes > 0 && inner.wal_bytes >= self.0.wal_max_bytes as u64
    }

    fn empty_log_of_clean_entry(&self, entry: &Entry, inner: &mut EntryInner) {
        if entry.flush_is_owed_or_in_flight() {
            return;
        }
        let name = inner.name.clone();
        let saved = self.save_hot_image(&name, entry, inner);
        self.0.metrics.record_flush(&entry.id, saved.is_ok());
        if let Err(error) = saved {
            tracing::warn!("flush of context '{name}' failed (will retry): {error}");
        }
        if inner.wal_bytes > 0 {
            entry.dirty.store(true, Ordering::Relaxed);
        }
    }

    /// One entry's eviction: persist if dirty, drop the graph, clear
    /// the cached vectors except those whose save failed. `false`
    /// means nothing was freed — the entry got pinned since the
    /// caller's sweep, its save failed (it stays
    /// resident rather than losing writes), or a concurrent eviction
    /// already cleared it. That last case matters: two budget sweeps
    /// snapshot the directory under a shared lock and can carry the
    /// same candidate, so the loser must report `false` or the caller
    /// subtracts its bytes from the residency estimate a second time.
    ///
    /// The common case persists BEFORE the entry's write lock below is
    /// taken, via [`Self::flush_bm25`] and [`Self::flush_entry`] —
    /// both already stage their disk work (serialize + fsync) with
    /// the lock released (see `flush_entry`'s doc comment) and re-take
    /// it only to publish. Calling them here, instead of this function
    /// doing its own lock-held save the way it once did unconditionally,
    /// means an eviction no longer stalls every reader and writer of
    /// the `context` for as long as the image takes to land — the same
    /// stall `flush_entry` was written to avoid in the first place.
    /// The lock-held save below still exists as the fallback for the
    /// rare case a rival flush is already mid-flight when this call
    /// starts: `flush_entry`'s own claim would just lose that race and
    /// no-op, and skipping the drop-to-Cold below in that case would
    /// mean the caller's eviction sweep might never make progress on a
    /// `context` under sustained write pressure.
    pub(crate) fn evict_entry(&self, name: &str, entry: &Entry) -> bool {
        // On a replica nothing is ever dirty (writes are refused), so
        // the flush attempts are structurally no-ops — skipped for
        // clarity, alongside the one genuine writer below (the passage
        // store's best-effort compaction), which must not touch a
        // cache the tailer owns.
        if !self.is_replica() {
            self.flush_bm25(name, entry);
            self.flush_entry(name, entry);
        }

        let mut guard = entry.inner.write();
        let inner = &mut *guard;
        // Re-check under the write lock; the entry may have changed
        // between the snapshot and now.
        if inner.meta.pinned {
            return false;
        }
        let dropped_the_graph = matches!(inner.slot, Slot::Hot(_));
        let mut freed = false;
        if dropped_the_graph {
            // Still dirty/flushing after the attempt above: either a
            // rival flush was already mid-flight (its own claim swap
            // made `flush_entry` above a no-op) or `flush_entry` itself
            // lost a race and backed off. Either way the durable image
            // is stale or absent, so fall back to saving it here, under
            // the lock, same as this function always did — the rare
            // cost of a lock-held serialize+fsync only on the rare
            // path where flush and eviction land on the same entry at
            // the same instant.
            if entry.flush_is_owed_or_in_flight() {
                if let Err(error) = self.save_hot_image(name, entry, inner) {
                    tracing::warn!(
                        "context '{name}' stays resident, eviction save failed: {error}"
                    );
                    self.0.metrics.record_eviction(false);
                    return false;
                }
            } else {
                inner.stats = ContextStats::of(hot_context(inner));
            }
            inner.slot = Slot::Cold;
            // Bump so a flush that staged its image before this
            // eviction can tell, once it re-locks, that the slot it
            // captured is gone — a later reload plus that flush's
            // re-publish would otherwise resurrect a stale image over
            // whatever was written after the reload.
            inner.image_generation += 1;
            // Absolute, via the same path every other residency change
            // uses (#562 item 11) — `counted_bytes = 0` directly had no
            // type or visibility (`pub(crate)`) backstop keeping it in
            // sync with `resident_estimate`, and `enforce_budget` is
            // not its only caller (a direct `evict_entry` call, as
            // tests make, must self-correct the global estimate too).
            // `enforce_budget`'s own absolute store right after this
            // returns makes the delta this applies here redundant but
            // harmless for that caller.
            self.recount_entry(inner);
            freed = true;
        }
        drop(guard);

        // Dropping the passage store loses nothing (its log is fsynced
        // per batch); a best-effort compaction first just spares the
        // next load a replay. Failure changes neither. Not on a
        // replica: a compaction rewrites the snapshot and truncates
        // the log — files the manifest owns — so there the store is
        // dropped as-is (the log replays on the next load, as it
        // always may).
        if !self.is_replica()
            && let Some(store) = entry.passages.lock().as_ref()
            && store.pending_log_bytes() > 0
            && let Err(error) = store.compact()
        {
            tracing::warn!("passages for '{name}' evicted uncompacted: {error}");
        }
        {
            let mut inner = entry.inner.write();
            if let Some(store) = entry.passages.lock().take() {
                freed = true;
                // Cold from here on: readers use these cached sizes
                // instead of re-`stat`ing the files, and the entry lock
                // keeps them from seeing the store gone but its sizes
                // not yet recorded.
                entry
                    .evicted_passage_seq
                    .store(store.watermark(), Ordering::Relaxed);
                let bytes = store.disk_bytes();
                inner.passages_wal_bytes = bytes.log;
                entry.disk.lock().passages_bytes = bytes.snapshot;
            }
        }
        // Same best-effort posture for a dirty index: saving it spares
        // the next residency a re-tokenization. `flush_bm25` above
        // already persisted it if it was dirty, so `bm25_dirty` is
        // normally already clear here and this is just a `take()`.
        {
            let mut bm25 = entry.bm25.write();
            if let Some(index) = bm25.take() {
                freed = true;
                if !self.is_replica()
                    && entry.bm25_dirty.swap(false, Ordering::Relaxed)
                    && let Err(error) =
                        write_atomic(&bm25_path(&self.0.data_dir, &entry.id), &index.to_bytes())
                {
                    tracing::warn!("BM25 index for '{name}' evicted unpersisted: {error}");
                }
            }
        }
        self.settle_vector_saves(entry, OwedSave::is_due_again);
        freed |= entry
            .passage_vectors_save
            .drop_unless_owed(&entry.passage_vectors);
        freed |= entry.vectors_save.drop_unless_owed(&entry.vectors);
        if entry.unsaved_vectors_footprint() > 0 {
            self.0.metrics.record_eviction(false);
        } else if dropped_the_graph {
            self.0.metrics.record_eviction(true);
        }
        freed
    }
}

pub(crate) struct CacheResidency {
    passage_store: Option<std::sync::Weak<crate::passages::PassageStore>>,
    passage_bytes: usize,
    bm25_resident: bool,
    passage_vectors_resident: bool,
}

impl Entry {
    fn flush_is_owed_or_in_flight(&self) -> bool {
        self.dirty.load(Ordering::Relaxed) || self.flushing.load(Ordering::Relaxed)
    }

    fn cache_residency(&self) -> CacheResidency {
        let passages = self.passages.lock();
        CacheResidency {
            passage_store: passages.as_ref().map(Arc::downgrade),
            passage_bytes: passages.as_ref().map_or(0, |store| store.footprint()),
            bm25_resident: self.bm25.try_read().is_some_and(|index| index.is_some()),
            passage_vectors_resident: self
                .passage_vectors
                .try_lock()
                .is_some_and(|store| store.is_some()),
        }
    }

    fn cache_bytes_gained_since(&self, before: &CacheResidency) -> Option<usize> {
        let (passage_bytes, kept_its_store) = {
            let passages = self.passages.lock();
            let store = passages.as_ref()?;
            let kept = before
                .passage_store
                .as_ref()
                .is_some_and(|was| std::ptr::eq(was.as_ptr(), Arc::as_ptr(store)));
            (store.footprint(), kept)
        };
        let mut gained = passage_bytes;
        if kept_its_store {
            gained = gained.saturating_sub(before.passage_bytes);
        }
        if !(kept_its_store && before.bm25_resident) {
            gained += self.bm25_bytes_unless_locked();
        }
        if !(kept_its_store && before.passage_vectors_resident) {
            gained += self.passage_vector_bytes_unless_locked();
        }
        Some(gained)
    }

    fn bm25_bytes_unless_locked(&self) -> usize {
        self.bm25
            .try_read()
            .and_then(|index| index.as_ref().map(|index| index.footprint()))
            .unwrap_or(0)
    }

    fn passage_vector_bytes_unless_locked(&self) -> usize {
        self.passage_vectors
            .try_lock()
            .and_then(|store| store.as_ref().map(|store| store.footprint()))
            .unwrap_or(0)
    }
}

/// `logged_write`'s post-write recovery flush: whether it landed
/// changes nothing else observable — `flush_entry` itself always runs
/// once `wal_behind` is set, regardless of its own success, and every
/// real persistence effect happens inside that call. This warn is the
/// ONLY thing gated on the outcome, so a mutated `!` here has no
/// behavioral test that can catch it.
#[mutants::skip]
fn warn_if_recovery_flush_missed(name: &str, flushed: bool) {
    if !flushed {
        tracing::warn!(
            context = %name,
            "post-write recovery flush did not land immediately; \
             the WAL for this write is no longer trustworthy and durability \
             now depends on the next periodic flush landing before a crash"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::test_support::{
        assoc_op, loaded_map, plain, rendered, scratch_dir, stem_on_disk, test_id,
    };

    #[test]
    fn ensure_hot_records_hits_and_loads() {
        let dir = scratch_dir("m-cache");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state.flush_dirty();
        }

        // A fresh boot leaves the context cold: the first read loads
        // from disk, the second is a pure hit.
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert!(rendered(&state).contains("taguru_cache_loads_total{outcome=\"ok\"} 1"));
        state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert!(rendered(&state).contains("taguru_cache_hits_total 1"));

        // Gauges come from the registry itself.
        assert!(rendered(&state).contains("taguru_contexts_registered 1"));
        assert!(rendered(&state).contains("taguru_contexts_resident 1"));

        let _ = fs::remove_dir_all(dir);
    }

    /// The `TAGURU_CONTEXT_QUOTAS` parser (issue #136) accepts the
    /// documented shape and refuses every trap — a declaration that
    /// silently failed to arm is an unbounded `context`, so anything
    /// short of exactly-as-documented must stop the boot.
    #[test]
    fn context_quota_parsing_accepts_the_shape_and_refuses_the_traps() {
        assert!(parse_context_quotas(None).unwrap().is_empty());

        let quotas = parse_context_quotas(Some(
            r#"{"cef2e28b-43f0-4b6c-8201-abab0785399f": {"storage_bytes": 1024, "cache_bytes": 2048},
                "ead6ef03-d61e-460c-933d-6d450c50a1e5": {"storage_bytes": 512}}"#,
        ))
        .unwrap();
        assert_eq!(
            quotas["cef2e28b-43f0-4b6c-8201-abab0785399f"].storage_bytes,
            Some(1024)
        );
        assert_eq!(
            quotas["cef2e28b-43f0-4b6c-8201-abab0785399f"].cache_bytes,
            Some(2048)
        );
        assert_eq!(
            quotas["ead6ef03-d61e-460c-933d-6d450c50a1e5"].storage_bytes,
            Some(512)
        );
        assert_eq!(
            quotas["ead6ef03-d61e-460c-933d-6d450c50a1e5"].cache_bytes,
            None
        );

        // A key that is not a context id would match no context ever and
        // so silently leave it uncapped — a display name refuses boot
        // by name, as does a non-canonical spelling of an id (#966).
        for key in ["sake", "CEF2E28B-43F0-4B6C-8201-ABAB0785399F"] {
            let error =
                parse_context_quotas(Some(&format!(r#"{{"{key}": {{"storage_bytes": 1}}}}"#)))
                    .unwrap_err();
            assert!(
                error.contains(&format!("'{key}' is not a context id")),
                "{key}: {error}"
            );
        }

        // Set-but-empty, broken JSON, a ceiling-less quota, a typo'd
        // field name, and a zero ceiling: each refuses loudly.
        for broken in [
            "",
            "   ",
            "{not json}",
            r#"{"cef2e28b-43f0-4b6c-8201-abab0785399f": {}}"#,
            r#"{"cef2e28b-43f0-4b6c-8201-abab0785399f": {"storage_byte": 1}}"#,
            r#"{"cef2e28b-43f0-4b6c-8201-abab0785399f": {"storage_bytes": 0}}"#,
            r#"{"cef2e28b-43f0-4b6c-8201-abab0785399f": {"cache_bytes": 0, "storage_bytes": 1}}"#,
        ] {
            assert!(parse_context_quotas(Some(broken)).is_err(), "{broken:?}");
        }
    }

    /// The storage ceiling refuses growth writes once the file family
    /// reaches it — through the live WAL lane before any flush, and
    /// through the flush-stamped snapshot lanes after one (gauges off,
    /// proving the quota alone keeps the disk sweep alive) — while the
    /// shrink paths stay open and an uncapped sibling never notices.
    #[test]
    fn storage_quota_refuses_growth_and_keeps_the_shrink_paths_open() {
        let dir = scratch_dir("storage-quota");
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                context_quotas: HashMap::from([(
                    test_id("capped"),
                    ContextQuota {
                        storage_bytes: Some(1),
                        cache_bytes: None,
                    },
                )]),
                ..BootOptions::default()
            },
        )
        .unwrap();

        // Creation is never gated: a declared name may not exist yet.
        state
            .create_if_absent(&test_id("capped"), "capped", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // The first write lands — nothing is on disk yet — and its WAL
        // append alone carries the family past the one-byte ceiling.
        state
            .add_associations(
                &state.id_of("capped"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let refused = state.add_associations(
            &state.id_of("capped"),
            vec![assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md"))],
            Deadline::unbounded(),
        );
        let Err(AccessError::QuotaExceeded(message)) = refused else {
            panic!("growth past the ceiling must refuse, got {refused:?}");
        };
        assert!(message.contains("storage quota"), "{message}");
        assert!(message.contains("retract or compact"), "{message}");
        let aliases = state.add_aliases(
            &state.id_of("capped"),
            &BTreeMap::from([("酒蔵".to_string(), "蔵".to_string())]),
            &BTreeMap::new(),
        );
        assert!(
            matches!(aliases, Err(AccessError::QuotaExceeded(_))),
            "aliases are the other growth family: {aliases:?}"
        );

        // The shrink paths stay open at the ceiling…
        state
            .retract_source(&state.id_of("capped"), "keep.md")
            .unwrap();
        state
            .compact_context(&state.id_of("capped"), Deadline::unbounded())
            .unwrap();
        // …and after a flush moves the bytes from the live lane into
        // the snapshot lanes (the WAL truncates; the image and meta
        // keep the family over this ceiling), growth still refuses —
        // the flush-time bookkeeping is what the gate reads.
        state.flush_dirty();
        assert!(matches!(
            state.add_associations(
                &state.id_of("capped"),
                vec![assoc_op("蔵", "産地", "灘", 1.0, Some("keep.md"))],
                Deadline::unbounded(),
            ),
            Err(AccessError::QuotaExceeded(_))
        ));
        // The lock-free read the import admission uses agrees.
        assert!(
            state
                .storage_quota_refusal(&state.id_of("capped"))
                .is_some()
        );

        // An uncapped sibling never notices any of this.
        state
            .create("free", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("free"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(state.storage_quota_refusal(&state.id_of("free")), None);

        let _ = fs::remove_dir_all(dir);
    }

    /// #562 item 1: a quota refusal must still `touch`/`enforce_budget`
    /// on its way out. Before the fix, the two quantitative refusals in
    /// `logged_write` returned early via a bare `return Err`, skipping
    /// the tail of the function entirely — the promotion `ensure_hot`
    /// just did (and `recount_entry` already counted) never reached the
    /// budget sweep, and the entry's `last_touch` stayed frozen, so a
    /// repeatedly-refused `context` would look like the LRU's oldest
    /// victim on the next sweep despite being the most recently hit.
    #[test]
    fn storage_quota_refusal_still_touches_and_sweeps() {
        let dir = scratch_dir("quota-refusal-touch");
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                context_quotas: HashMap::from([(
                    test_id("capped"),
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
            .create_if_absent(&test_id("capped"), "capped", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // First write lands (nothing on disk yet) and carries the
        // family past the one-byte ceiling; the entry is touched on
        // the way out, as any successful write is.
        state
            .add_associations(
                &state.id_of("capped"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let entry = state.lookup_named("capped").unwrap();
        let touch_after_success = entry.last_touch.load(Ordering::Relaxed);
        assert_ne!(touch_after_success, 0);

        // Second write refuses on the quota — and must still touch.
        let refused = state.add_associations(
            &state.id_of("capped"),
            vec![assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md"))],
            Deadline::unbounded(),
        );
        assert!(matches!(refused, Err(AccessError::QuotaExceeded(_))));
        let touch_after_refusal = entry.last_touch.load(Ordering::Relaxed);
        assert!(
            touch_after_refusal > touch_after_success,
            "a quota refusal must still touch the entry: {touch_after_success} -> {touch_after_refusal}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// Same claim as
    /// [`storage_quota_refusal_still_touches_and_sweeps`], for the
    /// other quantitative refusal in `logged_write`: the WAL-cap
    /// backstop.
    #[test]
    fn wal_cap_refusal_still_touches_and_sweeps() {
        let dir = scratch_dir("wal-cap-refusal-touch");
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                // Small enough that one association batch's WAL record
                // alone reaches it.
                wal_max_bytes: 1,
                ..BootOptions::default()
            },
        )
        .unwrap();

        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // First write lands (the cap is only checked before an append,
        // and `wal_bytes` starts at zero) — it alone carries the log
        // past the one-byte cap.
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();
        let touch_before = entry.last_touch.load(Ordering::Relaxed);

        let refused = state.add_associations(
            &state.id_of("sake"),
            vec![assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md"))],
            Deadline::unbounded(),
        );
        assert!(matches!(refused, Err(AccessError::Unpersisted(_))));
        let touch_after = entry.last_touch.load(Ordering::Relaxed);
        assert!(
            touch_after > touch_before,
            "a WAL-cap refusal must still touch the entry: {touch_before} -> {touch_after}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// Both refusal tests above boot with `cache_bytes = usize::MAX`,
    /// which structurally excludes any real interaction between the
    /// refusal's `touch`/`enforce_budget` call and the budget sweep
    /// itself — `enforce_budget`'s own cheap gate (`resident_estimate
    /// <= budget`) always short-circuits before the sweep loop runs.
    /// Here the ceiling is a real, impossibly tiny 1 byte: the refused
    /// write's own `enforce_budget(except = "capped")` call must run
    /// the genuine sweep, and since "capped" alone (excepted, holding
    /// real data) already exceeds the ceiling, the sweep must end
    /// saturated rather than silently no-op.
    #[test]
    fn a_quota_refusal_still_runs_a_real_budget_sweep_under_a_finite_ceiling() {
        let dir = scratch_dir("quota-refusal-real-budget-interaction");
        let state = AppState::boot_with(
            dir.clone(),
            1,
            None,
            BootOptions {
                context_quotas: HashMap::from([(
                    test_id("capped"),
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
            .create_if_absent(&test_id("capped"), "capped", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // First write lands (nothing on disk yet) and carries the
        // family past the one-byte storage ceiling.
        state
            .add_associations(
                &state.id_of("capped"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let refused = state.add_associations(
            &state.id_of("capped"),
            vec![assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md"))],
            Deadline::unbounded(),
        );
        assert!(matches!(refused, Err(AccessError::QuotaExceeded(_))));
        assert!(
            state.budget_saturated(),
            "the refusal's own enforce_budget call must run a real sweep \
             under the finite ceiling, not the usize::MAX no-op #562's \
             existing tests are structurally limited to"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// #562 item 8: `applied` is a caller-supplied closure with no
    /// contract capping its return at `ops.len()`. Before the fix, only
    /// the change-feed slice clamped it (`landed.min(ops.len())`) —
    /// `graph_revision` used the raw, unclamped value, so a closure
    /// that over-reports would inflate the revision past what the
    /// batch could ever justify.
    #[test]
    fn logged_writes_applied_count_is_clamped_to_the_batch_len() {
        let dir = scratch_dir("applied-clamp");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        let wal_ops = vec![WalOp::Associate(assoc_op("蔵", "杜氏", "高瀬", 1.0, None))];
        state
            .logged_write(
                &state.id_of("sake"),
                &wal_ops,
                |context| apply_in_order(context, &wal_ops),
                // Deliberately over-reports: claims 5 ops landed from a
                // batch of 1.
                |_| 5,
            )
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("sake").unwrap();
        let revision = entry.inner.read().graph_revision;
        assert_eq!(
            revision, 1,
            "graph_revision must clamp to the batch length, not trust an over-report"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// #562 item 2: a single `context` bigger than the whole cache must
    /// not wedge the cheap 1/64 gate open forever. Before the fix, once
    /// the eviction loop ran out of candidates (the oversized `context`
    /// is `except`, so the loop always skips it) while `total` was
    /// still over budget, nothing ever brought `resident_estimate`
    /// back under `cache_bytes` on its own — every subsequent write
    /// paid the full O(`contexts`) sweep, forever.
    #[test]
    fn a_context_bigger_than_the_cache_sets_and_clears_saturation() {
        let dir = scratch_dir("budget-saturation");
        let footprint = {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("big", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("big"),
                    vec![
                        assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                        assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md")),
                    ],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state
                .read_context(&state.id_of("big"), |context| context.footprint())
                .map_err(|_| "read")
                .unwrap()
        };

        // A budget half the size of the one context that exists —
        // `except` (the context this very write just touched) can
        // never be evicted to close the gap.
        let state =
            AppState::boot_with(dir.clone(), footprint / 2, None, BootOptions::default()).unwrap();
        state
            .add_associations(
                &state.id_of("big"),
                vec![assoc_op("蔵", "産地", "灘", 1.0, Some("keep.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        assert!(
            state.budget_saturated(),
            "a single over-budget `except` context must saturate the sweep"
        );

        // Free it directly (bypassing the `except` protection an
        // ordinary sweep would give it) and sweep again under a
        // different `except` name — with nothing left resident, the
        // flag must clear rather than stay wedged.
        let entry = state.lookup_named("big").unwrap();
        assert!(state.evict_entry("big", &entry));
        state.enforce_budget("unrelated");
        assert!(
            !state.budget_saturated(),
            "an empty sweep must clear the saturation flag"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// CodeRabbit catch on #572: the gate's saturated arm must SKIP the
    /// full sweep on an off-beat call, the same as the
    /// estimate-under-budget arm — not force one on every call while
    /// saturated, which would just relocate the "full sweep on every
    /// request" bug `budget_saturated` exists to fix onto a different
    /// condition. Proven by corrupting the estimate to a value only a
    /// real sweep's reconciling store would touch, then showing an
    /// off-beat call while saturated leaves it exactly as corrupted.
    #[test]
    fn a_saturated_sweep_skips_the_full_recount_off_the_reconciliation_beat() {
        let dir = scratch_dir("budget-saturation-off-beat");
        let footprint = {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("big", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("big"),
                    vec![
                        assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                        assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md")),
                    ],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state
                .read_context(&state.id_of("big"), |context| context.footprint())
                .map_err(|_| "read")
                .unwrap()
        };

        let state =
            AppState::boot_with(dir.clone(), footprint / 2, None, BootOptions::default()).unwrap();
        // This write's own `enforce_budget` call is the first
        // (`budget_ops == 0`, itself a forced `BUDGET_SWEEP_PERIOD`
        // sweep) — `big` is `except` and can never be evicted, so it
        // saturates.
        state
            .add_associations(
                &state.id_of("big"),
                vec![assoc_op("蔵", "産地", "灘", 1.0, Some("keep.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        assert!(state.budget_saturated());

        // A value only a real sweep's reconciling store would ever
        // produce — and deliberately still OVER budget, so the only
        // way this call could skip is the saturated-same-`except`
        // branch, not the (separate) under-budget self-heal one.
        let stale = i64::MAX;
        state.0.resident_estimate.store(stale, Ordering::Relaxed);
        // `budget_ops` is now 1 — off-beat, and `except` is still
        // `big`'s id — the exact same except the sweep above
        // saturated on (the write path passes `entry.id`).
        state.enforce_budget(&state.stem_of("big").unwrap());
        assert_eq!(
            state.0.resident_estimate.load(Ordering::Relaxed),
            stale,
            "an off-beat call while saturated must not re-sweep and correct the estimate"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The boundary `a_context_bigger_than_the_cache_...` above does
    /// not reach: `budget_saturated` must read `total > cache_bytes`,
    /// not `total >= cache_bytes` — the early return above it already
    /// handles every `total <= cache_bytes` case except the one where
    /// the eviction loop brings `total` down to EXACTLY `cache_bytes`,
    /// which only the final check at the end of the sweep sees.
    #[test]
    fn budget_saturated_is_false_when_the_sweep_lands_exactly_on_the_ceiling() {
        let dir = scratch_dir("budget-saturation-boundary");
        let footprint = {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            for name in ["a", "b"] {
                state
                    .create(name, ContextMeta::default())
                    .map_err(|_| "create")
                    .unwrap();
                state
                    .add_associations(
                        &state.id_of(name),
                        vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md"))],
                        Deadline::unbounded(),
                    )
                    .unwrap()
                    .unwrap();
            }
            state.flush_dirty();
            state
                .read_context(&state.id_of("a"), |context| context.footprint())
                .map_err(|_| "read")
                .unwrap()
        };

        // A budget of exactly one same-shaped context's worth: loading
        // both back — `a` first, `b` second — means `b`'s own read
        // (its `except`) evicts `a` (the LRU non-except candidate),
        // landing `total` exactly on `cache_bytes`, not under it.
        let state =
            AppState::boot_with(dir.clone(), footprint, None, BootOptions::default()).unwrap();
        state
            .read_context(&state.id_of("a"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        state
            .read_context(&state.id_of("b"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();

        assert!(
            !state.budget_saturated(),
            "landing exactly on the ceiling is not saturation"
        );
        let loaded = loaded_map(&state);
        assert!(
            !loaded["a"],
            "a must have been evicted to reach the ceiling exactly: {loaded:?}"
        );
        assert!(
            loaded["b"],
            "b is except for the triggering read and must stay resident: {loaded:?}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The cache ceiling's provability claim (issue #136): under
    /// pressure, a `context` past its declared ceiling is evicted before
    /// the LRU victim — so the eviction damage a saturating `context`
    /// can inflict on compliant residents is bounded by its ceiling,
    /// while recency still orders everything else.
    #[test]
    fn cache_ceiling_evicts_the_over_quota_context_before_the_lru_victim() {
        let dir = scratch_dir("cache-ceiling");
        // First boot: build three same-shaped contexts and measure one
        // footprint, so the second boot's budget can be sized to hold
        // exactly two of them.
        let footprint = {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            for name in ["old", "hog", "fresh"] {
                state
                    .create_if_absent(&test_id(name), name, ContextMeta::default())
                    .map_err(|_| "create")
                    .unwrap();
                state
                    .add_associations(
                        &state.id_of(name),
                        vec![
                            assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                            assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md")),
                        ],
                        Deadline::unbounded(),
                    )
                    .unwrap()
                    .unwrap();
            }
            state.flush_dirty();
            state
                .read_context(&state.id_of("old"), |context| context.footprint())
                .map_err(|_| "read")
                .unwrap()
        };

        let state = AppState::boot_with(
            dir.clone(),
            footprint * 5 / 2,
            None,
            BootOptions {
                context_quotas: HashMap::from([(
                    test_id("hog"),
                    ContextQuota {
                        storage_bytes: None,
                        cache_bytes: Some(1),
                    },
                )]),
                ..BootOptions::default()
            },
        )
        .unwrap();
        // old first (the would-be LRU victim), hog second (over its
        // ceiling, more recently used than old), fresh last (its load
        // pushes the total past the budget and triggers the sweep).
        for name in ["old", "hog", "fresh"] {
            state
                .read_context(&state.id_of(name), |context| context.association_count())
                .map_err(|_| "read")
                .unwrap();
        }
        let loaded = loaded_map(&state);
        assert!(
            !loaded["hog"],
            "the over-ceiling context must go first: {loaded:?}"
        );
        assert!(
            loaded["old"],
            "plain LRU would have evicted old — the ceiling reordered it: {loaded:?}"
        );
        assert!(loaded["fresh"], "{loaded:?}");

        let _ = fs::remove_dir_all(dir);
    }

    /// The counterpart to the test above: a `context` with a
    /// STORAGE-only quota (`cache_bytes: None`) must read as
    /// `over_ceiling == false` and behave as an ordinary LRU
    /// candidate, not get reordered ahead of the true LRU victim.
    /// Every existing `cache_bytes: None` quota test boots with
    /// `cache_bytes = usize::MAX`, so the sweep's sort/eviction never
    /// actually runs under real pressure to prove this either way —
    /// same three-`context` LRU shape, but under a real, tight budget.
    #[test]
    fn a_storage_only_quota_context_is_not_prioritized_for_eviction() {
        let dir = scratch_dir("cache-ceiling-storage-only");
        let footprint = {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            for name in ["old", "quota_no_cache", "fresh"] {
                state
                    .create_if_absent(&test_id(name), name, ContextMeta::default())
                    .map_err(|_| "create")
                    .unwrap();
                state
                    .add_associations(
                        &state.id_of(name),
                        vec![
                            assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                            assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md")),
                        ],
                        Deadline::unbounded(),
                    )
                    .unwrap()
                    .unwrap();
            }
            state.flush_dirty();
            state
                .read_context(&state.id_of("old"), |context| context.footprint())
                .map_err(|_| "read")
                .unwrap()
        };

        let state = AppState::boot_with(
            dir.clone(),
            footprint * 5 / 2,
            None,
            BootOptions {
                context_quotas: HashMap::from([(
                    test_id("quota_no_cache"),
                    ContextQuota {
                        storage_bytes: Some(u64::MAX),
                        cache_bytes: None,
                    },
                )]),
                ..BootOptions::default()
            },
        )
        .unwrap();
        // old first (the true LRU victim), quota_no_cache second
        // (storage-only quota, no cache ceiling), fresh last (its load
        // pushes the total past the budget and triggers the sweep).
        for name in ["old", "quota_no_cache", "fresh"] {
            state
                .read_context(&state.id_of(name), |context| context.association_count())
                .map_err(|_| "read")
                .unwrap();
        }
        let loaded = loaded_map(&state);
        assert!(
            !loaded["old"],
            "plain LRU must evict old — a storage-only quota must not \
             shield or reorder \"quota_no_cache\" ahead of it: {loaded:?}"
        );
        assert!(
            loaded["quota_no_cache"],
            "cache_bytes: None must read as \"not over ceiling\", not \
             silently prioritize this context for eviction: {loaded:?}"
        );
        assert!(loaded["fresh"], "{loaded:?}");

        let _ = fs::remove_dir_all(dir);
    }

    /// `over_ceiling`'s own comment calls the check "strictly over"
    /// (`engine.rs:677`): a `context` sitting exactly AT its declared
    /// `cache_bytes` ceiling must not be prioritized ahead of a plain
    /// LRU victim. Neither existing ceiling test pins this boundary —
    /// one is comfortably over (`cache_bytes: Some(1)`), the other has
    /// no ceiling at all.
    #[test]
    fn a_context_exactly_at_its_cache_ceiling_is_not_prioritized_for_eviction() {
        let dir = scratch_dir("cache-ceiling-exact-boundary");
        let footprint = {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            for name in ["old", "at_ceiling", "fresh"] {
                state
                    .create_if_absent(&test_id(name), name, ContextMeta::default())
                    .map_err(|_| "create")
                    .unwrap();
                state
                    .add_associations(
                        &state.id_of(name),
                        vec![
                            assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                            assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md")),
                        ],
                        Deadline::unbounded(),
                    )
                    .unwrap()
                    .unwrap();
            }
            state.flush_dirty();
            state
                .read_context(&state.id_of("old"), |context| context.footprint())
                .map_err(|_| "read")
                .unwrap()
        };

        let state = AppState::boot_with(
            dir.clone(),
            footprint * 5 / 2,
            None,
            BootOptions {
                context_quotas: HashMap::from([(
                    test_id("at_ceiling"),
                    ContextQuota {
                        storage_bytes: None,
                        cache_bytes: Some(footprint as u64),
                    },
                )]),
                ..BootOptions::default()
            },
        )
        .unwrap();
        for name in ["old", "at_ceiling", "fresh"] {
            state
                .read_context(&state.id_of(name), |context| context.association_count())
                .map_err(|_| "read")
                .unwrap();
        }
        let loaded = loaded_map(&state);
        assert!(
            !loaded["old"],
            "plain LRU must evict old — exactly AT the ceiling must not \
             count as over it: {loaded:?}"
        );
        assert!(
            loaded["at_ceiling"],
            "\"strictly over\" means AT the ceiling is not prioritized \
             for eviction: {loaded:?}"
        );
        assert!(loaded["fresh"], "{loaded:?}");

        let _ = fs::remove_dir_all(dir);
    }

    /// A `context` whose load failed answers the remembered refusal
    /// without touching the disk until the retry window elapses — a
    /// permanently corrupt `context` must not cost a read + full parse
    /// per request under client retries — and heals by itself on the
    /// first retry after the files are restored.
    #[test]
    fn a_failed_load_is_quarantined_until_the_retry_window_elapses() {
        let dir = scratch_dir("quarantine");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("a.md"))],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state.flush_dirty();
        }
        let image = image_path(&dir, &stem_on_disk(&dir, "sake"));
        let healthy = fs::read(&image).unwrap();
        let mut corrupt = healthy.clone();
        corrupt[8] = 0xFF; // the version field — refused by from_bytes
        fs::write(&image, &corrupt).unwrap();

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let AccessError::Load(first) = state
            .read_context(&state.id_of("sake"), |_| ())
            .unwrap_err()
        else {
            panic!("a corrupt image must refuse the read");
        };
        assert!(first.contains("corrupt"), "{first}");

        // Repair the file. Within the window the CACHED refusal still
        // answers — proof the disk is not consulted per request.
        fs::write(&image, &healthy).unwrap();
        let AccessError::Load(second) = state
            .read_context(&state.id_of("sake"), |_| ())
            .unwrap_err()
        else {
            panic!("the quarantine must still refuse");
        };
        assert!(second.contains("quarantined"), "{second}");
        assert!(
            rendered(&state).contains("taguru_cache_loads_total{outcome=\"failed\"} 1"),
            "a quarantined refusal is not a second load attempt"
        );

        // Past the window, the retry sees the repaired image and heals.
        state.age_load_failures("sake", LOAD_FAILURE_RETRY);
        let count = state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(count, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_and_eviction_record_their_outcomes() {
        let dir = scratch_dir("m-flush");
        let state = AppState::boot(dir.clone(), 1, None).unwrap();
        state
            .create("a", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .create("b", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .write_context("a", |context| {
                context.associate("私", "好き", "りんご", 1.0).unwrap();
            })
            .map_err(|_| "write")
            .unwrap();
        // Touching b evicts a under the one-byte budget.
        state
            .read_context(&state.id_of("b"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        let body = rendered(&state);
        assert!(
            body.contains("taguru_cache_evictions_total{outcome=\"ok\"} 1"),
            "{body}"
        );

        state
            .write_context("b", |context| {
                context.associate("用語", "意味", "定義", 1.0).unwrap();
            })
            .map_err(|_| "write")
            .unwrap();
        state.flush_dirty();
        // 2, not 1: evicting "a" above already flushed it (evict_entry
        // persists via flush_entry so its own write lock is never held
        // across the serialize+fsync — see evict_entry's doc comment),
        // and this flush_dirty tick adds "b"'s.
        assert!(
            rendered(&state).contains("taguru_flush_total{outcome=\"ok\"} 2"),
            "a flushed dirty context must count"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn unflushed_writes_survive_a_process_restart_via_the_wal() {
        let dir = scratch_dir("wal-restart");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op(
                        "青嶺酒造",
                        "創業年",
                        "1907年",
                        1.0,
                        Some("第1段落"),
                    )],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            // NO flush_dirty: dropping the state here is the crash.
            // The 5-second window would have eaten this write; the WAL
            // must not.
        }

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let recalled = state
            .read_context(&state.id_of("sake"), |context| context.recall("青嶺酒造"))
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(recalled.len(), 1, "the acknowledged write must survive");
        assert_eq!(recalled[0].object, "1907年");
        assert_eq!(
            recalled[0].attributions.len(),
            1,
            "attributions ride the WAL too"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_reappend_after_a_partial_apply_still_persists_acknowledged_ops() {
        // A partial apply trims the WAL back and re-appends just the
        // applied prefix. The trim durably removed the whole batch, so
        // if that re-append then fails, the ops the caller is being
        // told succeeded exist in memory only — logged_write must close
        // that crash window itself (an immediate image flush), not
        // leave it open until the next flush tick.
        let dir = scratch_dir("wal-reappend-fault");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            // Two concepts for the aliases to target, and an alias the
            // batch's second op will re-point — the conflict that makes
            // the apply partial.
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("青嶺酒造", "所在地", "京都酒造", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state
                .add_aliases(
                    &state.id_of("sake"),
                    &BTreeMap::from([("kyo".to_string(), "京都酒造".to_string())]),
                    &BTreeMap::new(),
                )
                .unwrap()
                .unwrap();

            // BTreeMap order: "aomine" applies first, "kyo" then
            // conflicts (re-pointing an existing alias). The batch
            // append itself succeeds; the fault fires on the re-append
            // of the applied prefix, right after the trim.
            wal::fail_appends_after(1);
            let partial = state
                .add_aliases(
                    &state.id_of("sake"),
                    &BTreeMap::from([
                        ("aomine".to_string(), "青嶺酒造".to_string()),
                        ("kyo".to_string(), "青嶺酒造".to_string()),
                    ]),
                    &BTreeMap::new(),
                )
                .unwrap()
                .unwrap_err();
            assert_eq!(
                partial.applied, 1,
                "the first alias landed before the conflict"
            );
            // NO flush_dirty: dropping the state here is the crash.
        }

        let reborn = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let aliases = reborn
            .read_context(&reborn.id_of("sake"), |context| {
                context
                    .concept_aliases()
                    .into_iter()
                    .map(|(alias, canonical)| (alias.to_string(), canonical.to_string()))
                    .collect::<Vec<_>>()
            })
            .map_err(|_| "read")
            .unwrap();
        assert!(
            aliases
                .iter()
                .any(|(alias, canonical)| alias == "aomine" && canonical == "青嶺酒造"),
            "the acknowledged alias must survive the crash: {aliases:?}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_wal_trim_after_a_partial_apply_keeps_the_untried_tail_from_replaying() {
        // A partial apply trims the untried tail back out of the WAL.
        // If that trim itself fails, the tail sits on disk looking
        // exactly like applied records — and replay does not stop at
        // the rejection the live apply stopped at, so a crash would
        // apply ops the caller was just told failed. logged_write must
        // close that window itself: an immediate image flush whose
        // watermark retires the whole batch's seqs.
        let dir = scratch_dir("wal-trim-fault");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("青嶺酒造", "所在地", "京都酒造", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state
                .add_aliases(
                    &state.id_of("sake"),
                    &BTreeMap::from([("kyo".to_string(), "京都酒造".to_string())]),
                    &BTreeMap::new(),
                )
                .unwrap()
                .unwrap();

            // BTreeMap order: "aomine" applies, "kyo" conflicts
            // (re-pointing an existing alias) and stops the batch,
            // "mine" is never tried. The batch append succeeds; the
            // fault fires on the trim that should carry "kyo" and
            // "mine" back off the disk.
            wal::fail_truncates_after(0);
            let partial = state
                .add_aliases(
                    &state.id_of("sake"),
                    &BTreeMap::from([
                        ("aomine".to_string(), "青嶺酒造".to_string()),
                        ("kyo".to_string(), "青嶺酒造".to_string()),
                        ("mine".to_string(), "青嶺酒造".to_string()),
                    ]),
                    &BTreeMap::new(),
                )
                .unwrap()
                .unwrap_err();
            assert_eq!(
                partial.applied, 1,
                "only the first alias landed before the conflict"
            );
            // NO flush_dirty: dropping the state here is the crash.
        }

        let reborn = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let aliases = reborn
            .read_context(&reborn.id_of("sake"), |context| {
                context
                    .concept_aliases()
                    .into_iter()
                    .map(|(alias, canonical)| (alias.to_string(), canonical.to_string()))
                    .collect::<Vec<_>>()
            })
            .map_err(|_| "read")
            .unwrap();
        assert!(
            aliases
                .iter()
                .any(|(alias, canonical)| alias == "aomine" && canonical == "青嶺酒造"),
            "the acknowledged alias must survive the crash: {aliases:?}"
        );
        assert!(
            aliases
                .iter()
                .any(|(alias, canonical)| alias == "kyo" && canonical == "京都酒造"),
            "the conflicting alias must keep its original target: {aliases:?}"
        );
        assert!(
            !aliases.iter().any(|(alias, _)| alias == "mine"),
            "an op the caller was told failed must not replay into existence: {aliases:?}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_flush_whose_snapshot_predates_a_delete_does_not_resurrect_the_files() {
        let dir = scratch_dir("delete-vs-flush");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("victim", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("victim"),
                vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        // The flusher's world an instant before the delete: entry Arcs
        // cloned out of the registry, the victim still dirty.
        let stale = state.snapshot();
        let stem = state.stem_of("victim").unwrap();
        state.delete(&state.id_of("victim")).unwrap().unwrap();

        // Even if a stale handle re-marks the entry dirty (delete does
        // clear the flag, but that is an optimization), the tombstone
        // is what must hold.
        for entry in &stale {
            entry.dirty.store(true, Ordering::Relaxed);
        }
        // The flusher arrives late and works through its stale snapshot.
        for entry in &stale {
            assert!(
                !state.flush_entry("victim", entry),
                "a deleted context must not flush"
            );
        }

        for suffix in [
            "ctx",
            "meta.json",
            "sources.json",
            "vectors.bin",
            "wal.jsonl",
        ] {
            let path = dir.join(format!("{stem}.{suffix}"));
            assert!(
                !path.exists(),
                "{} came back after the delete",
                path.display()
            );
        }
        // The resurrection a user would see: a reboot re-registering
        // it. A real reboot means the old process is gone — and the
        // directory lock with it.
        drop(state);
        let reborn = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert_eq!(
            reborn.context_count(),
            0,
            "the deleted context re-registered on boot"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn wal_growth_is_visible_and_the_cap_refuses_further_writes() {
        let dir = scratch_dir("wal-gauge");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            assert_eq!(state.gauge_snapshot().wal_bytes, 0);
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            let grown = state.gauge_snapshot().wal_bytes;
            assert!(grown > 0, "an append must show in the gauge");
            assert!(rendered(&state).contains("taguru_wal_appends_total{outcome=\"ok\"} 1"));
            assert!(rendered(&state).contains(&format!("taguru_wal_bytes {grown}")));
            state.flush_dirty();
            assert_eq!(
                state.gauge_snapshot().wal_bytes,
                0,
                "truncation must zero the gauge"
            );

            // Leave an unflushed write behind for the reboot check.
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("青嶺酒造", "杜氏", "高瀬", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
        }

        // Registration alone — no touch — must already see the
        // leftover log, or the first scrapes after a reboot lie.
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert!(
            state.gauge_snapshot().wal_bytes > 0,
            "boot must stat leftover logs"
        );

        // A tiny cap: the first write passes (the log is empty), the
        // second is refused — the backstop for a flush that never
        // succeeds again.
        let capped_dir = scratch_dir("wal-capped");
        let state = AppState::boot_with(
            capped_dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                wal_max_bytes: 1,
                ..BootOptions::default()
            },
        )
        .unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("a", "l", "b", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let refused = state.add_associations(
            &state.id_of("sake"),
            vec![assoc_op("c", "l", "d", 1.0, None)],
            Deadline::unbounded(),
        );
        assert!(
            matches!(refused, Err(AccessError::Unpersisted(_))),
            "over the cap the write must be refused: {refused:?}"
        );

        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(capped_dir);
    }

    #[test]
    #[cfg(unix)]
    fn health_follows_the_flusher_down_and_back_up() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch_dir("health");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state.flush_dirty();
        assert!(state.metrics().flush_is_healthy());
        let stamped = state.metrics().last_flush_success_epoch();
        assert!(stamped > 0, "a successful flush must stamp the gauge");
        assert!(rendered(&state).contains(&format!(
            "taguru_last_flush_success_timestamp_seconds {stamped}"
        )));

        // The disk goes bad: the next flush fails, health turns with it.
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("青嶺酒造", "杜氏", "高瀬", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(state.flush_dirty().is_empty());
        assert!(!state.metrics().flush_is_healthy());

        // The disk recovers: the next tick heals the signal.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(state.flush_dirty(), vec!["sake".to_string()]);
        assert!(state.metrics().flush_is_healthy());

        let _ = fs::remove_dir_all(dir);
    }

    /// Makes `id`'s image un-publishable without touching any other
    /// `context`: a non-empty directory where the image belongs makes
    /// `commit_staged`'s rename fail for this family alone.
    fn block_image(dir: &std::path::Path, id: &str) {
        let image = image_path(dir, id);
        let _ = fs::remove_file(&image);
        fs::create_dir_all(image.join("blocker")).unwrap();
    }

    fn unblock_image(dir: &std::path::Path, id: &str) {
        fs::remove_dir_all(image_path(dir, id)).unwrap();
    }

    fn dirty_write(state: &AppState, id: &str, object: &str) {
        state
            .add_associations(
                id,
                vec![assoc_op("青嶺酒造", "杜氏", object, 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
    }

    /// A staging failure hands the entry back exactly as the next flush
    /// needs it: `dirty` re-set, `flushing` released, the failure on
    /// `/health` — all settled before the flush returns, so a later
    /// flush both runs and heals the degradation.
    #[test]
    fn a_staging_failure_leaves_the_entry_ready_for_a_healing_flush() {
        let dir = scratch_dir("flush-stage-fail");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();
        dirty_write(&state, &id, "高瀬");
        let entry = state.lookup_id(&id).unwrap();

        // The flush's first persistence op is the image stage.
        crate::storage::fail_persistence_ops_after(0);
        assert!(!state.flush_entry("sake", &entry));
        assert!(
            !crate::storage::clear_persistence_fault(),
            "the stage must be what failed"
        );
        assert!(entry.dirty.load(Ordering::Relaxed), "the write stays owed");
        assert!(
            !entry.flushing.load(Ordering::Relaxed),
            "the claim is released"
        );
        assert!(!state.metrics().flush_is_healthy());

        assert_eq!(state.flush_dirty(), vec!["sake".to_string()]);
        assert!(state.metrics().flush_is_healthy());
        let _ = fs::remove_dir_all(dir);
    }

    /// The post-write recovery flush and the periodic flusher must key
    /// the failing set the same way: a recovery-path failure (which
    /// `logged_write` drives with the id as the name) used to land under
    /// the id while the periodic success cleared the display name,
    /// latching `/health` degraded forever.
    #[test]
    fn a_recovery_flush_failure_is_healed_by_a_later_periodic_success() {
        let dir = scratch_dir("flush-heal-recovery");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();
        dirty_write(&state, &id, "高瀬");
        block_image(&dir, &id);
        let entry = state.lookup_id(&id).unwrap();
        assert!(!state.flush_entry(&id, &entry));
        assert!(!state.metrics().flush_is_healthy());

        unblock_image(&dir, &id);
        assert_eq!(state.flush_dirty(), vec!["sake".to_string()]);
        assert!(
            state.metrics().flush_is_healthy(),
            "the periodic success must heal the recovery-path failure"
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// A deleted `context` never flushes again, so its unhealed failure
    /// must leave the set with it, or `/health` stays 503 forever.
    #[test]
    fn deleting_a_failing_context_clears_flush_degradation() {
        let dir = scratch_dir("flush-heal-delete");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();
        dirty_write(&state, &id, "高瀬");
        block_image(&dir, &id);
        assert!(state.flush_dirty().is_empty());
        assert!(!state.metrics().flush_is_healthy());

        unblock_image(&dir, &id);
        state.delete(&id).unwrap().unwrap();
        assert!(
            state.metrics().flush_is_healthy(),
            "deleting the failing context must clear the degradation"
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// Names are not unique: one same-named `context`'s success must not
    /// clear another's failure, which a name-keyed set did.
    #[test]
    fn a_same_named_contexts_success_does_not_hide_anothers_failure() {
        let dir = scratch_dir("flush-heal-same-name");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let failing = state.create("sake", ContextMeta::default()).unwrap();
        let healthy = state.create("sake", ContextMeta::default()).unwrap();
        dirty_write(&state, &failing, "高瀬");
        block_image(&dir, &failing);
        let failing_entry = state.lookup_id(&failing).unwrap();
        assert!(!state.flush_entry("sake", &failing_entry));

        dirty_write(&state, &healthy, "高瀬");
        let healthy_entry = state.lookup_id(&healthy).unwrap();
        assert!(state.flush_entry("sake", &healthy_entry));
        assert!(
            !state.metrics().flush_is_healthy(),
            "the other same-named context is still failing"
        );
        unblock_image(&dir, &failing);
        let _ = fs::remove_dir_all(dir);
    }

    /// #562 item 9: `flush_entry`'s early back-off for a rival flush
    /// already in flight is a legitimate no-op, not a failure — it
    /// must not touch `record_flush` (so `/health` stays green), but
    /// it also must not go completely silent: `taguru_flush_total`'s
    /// `skipped` outcome is the always-on counter for exactly this,
    /// where the periodic flusher's own tick otherwise has no signal
    /// that this entry's flush did not land this round.
    #[test]
    fn flush_entrys_flushing_backoff_is_skipped_not_failed() {
        let dir = scratch_dir("flush-skipped");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("sake").unwrap();
        entry.flushing.store(true, Ordering::Relaxed);
        assert!(
            !state.flush_entry("sake", &entry),
            "the backoff must report nothing published"
        );
        entry.flushing.store(false, Ordering::Relaxed);

        assert!(
            rendered(&state).contains("taguru_flush_total{outcome=\"skipped\"} 1"),
            "the backoff must count as skipped"
        );
        assert!(
            rendered(&state).contains("taguru_flush_total{outcome=\"failed\"} 0"),
            "a legitimate no-op must never count as failed"
        );
        assert!(
            state.metrics().flush_is_healthy(),
            "a skipped flush must not degrade /health"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn writes_racing_the_flusher_survive_a_restart() {
        use std::thread;

        let dir = scratch_dir("flush-race");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            let writer = {
                let state = state.clone();
                thread::spawn(move || {
                    for index in 0..100 {
                        state
                            .add_associations(
                                &state.id_of("sake"),
                                vec![assoc_op(&format!("s{index}"), "l", "o", 1.0, None)],
                                Deadline::unbounded(),
                            )
                            .unwrap()
                            .unwrap();
                    }
                })
            };
            // Flush continuously while the writes land, so staging and
            // publication interleave with appends every which way. The
            // dangerous outcome is a truncation eating a record the
            // published image does not contain.
            while !writer.is_finished() {
                state.flush_dirty();
            }
            writer.join().unwrap();
            // No final flush: the drop is the crash, and some tail of
            // writes lives only in the WAL.
        }

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let count = state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(count, 100, "every acknowledged write must survive");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_budget_gate_tracks_loads_writes_pins_and_deletes() {
        let dir = scratch_dir("estimate");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let after_write = state.0.resident_estimate.load(Ordering::Relaxed);
        assert!(after_write > 0, "a resident written context must count");

        // Pinning moves it out of the budget's world…
        state
            .update_meta(&state.id_of("sake"), None, Some(true), None, None)
            .unwrap()
            .unwrap();
        assert_eq!(state.0.resident_estimate.load(Ordering::Relaxed), 0);
        // …and unpinning brings it back.
        state
            .update_meta(&state.id_of("sake"), None, Some(false), None, None)
            .unwrap()
            .unwrap();
        assert!(state.0.resident_estimate.load(Ordering::Relaxed) >= after_write);

        state.delete(&state.id_of("sake")).unwrap().unwrap();
        assert_eq!(state.0.resident_estimate.load(Ordering::Relaxed), 0);

        let _ = fs::remove_dir_all(dir);
    }

    /// #562 item 11: `evict_entry`'s own zeroing of the freed entry's
    /// contribution must go through the one absolute-recount path
    /// every other residency change uses, not a direct
    /// `counted_bytes = 0` — that direct write only stayed correct
    /// because its sole production caller (`enforce_budget`) always
    /// re-derives the global estimate right after, an invariant
    /// nothing enforced. Calling `evict_entry` on its own, as this
    /// test does, is exactly the case that invariant did not cover.
    #[test]
    fn evict_entry_self_corrects_the_resident_estimate_without_a_sweep() {
        let dir = scratch_dir("evict-self-corrects");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        assert!(state.0.resident_estimate.load(Ordering::Relaxed) > 0);

        let entry = state.lookup_named("sake").unwrap();
        assert!(state.evict_entry("sake", &entry));
        assert_eq!(
            state.0.resident_estimate.load(Ordering::Relaxed),
            0,
            "an eviction called directly, outside enforce_budget's own absolute \
             store, must still bring the global estimate down to zero"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_flusher_stalled_on_another_context_cannot_resurrect_a_delete() {
        use std::thread;
        use std::time::Duration;

        let dir = scratch_dir("delete-mid-flush");
        for round in 0..12 {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            for name in ["decoy", "victim"] {
                state
                    .create(name, ContextMeta::default())
                    .map_err(|_| "create")
                    .unwrap();
                state
                    .add_associations(
                        &state.id_of(name),
                        vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                        Deadline::unbounded(),
                    )
                    .unwrap()
                    .unwrap();
            }

            // A periodic flusher mid-run: it snapshots BOTH contexts,
            // then stalls on the decoy's lock — in the rounds where the
            // decoy comes first in its iteration order — while the
            // delete below runs to completion. The stalled half then
            // reaches the victim through its stale handle. Whatever the
            // iteration order, the end state must be identical: the
            // victim stays deleted.
            let decoy = state.lookup_named("decoy").unwrap();
            let hold = decoy.inner.write();
            let flusher = {
                let state = state.clone();
                thread::spawn(move || {
                    state.flush_dirty();
                })
            };
            thread::sleep(Duration::from_millis(20)); // flusher snapshots, then parks on the decoy
            let stem = state.stem_of("victim").unwrap();
            state.delete(&state.id_of("victim")).unwrap().unwrap();
            drop(hold);
            flusher.join().unwrap();

            for suffix in [
                "ctx",
                "meta.json",
                "sources.json",
                "vectors.bin",
                "wal.jsonl",
            ] {
                let path = dir.join(format!("{stem}.{suffix}"));
                assert!(
                    !path.exists(),
                    "round {round}: {} survived the delete",
                    path.display()
                );
            }
            // A reboot's view — with the old generation (and its
            // directory lock) gone first, as in any real reboot.
            drop(state);
            let reborn = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            assert_eq!(
                reborn.context_count(),
                1,
                "round {round}: only the decoy may remain"
            );
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn alias_removal_survives_a_restart_via_the_wal() {
        let dir = scratch_dir("unalias-wal");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("青嶺酒造", "創業年", "1907年", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state
                .add_aliases(
                    &state.id_of("sake"),
                    &BTreeMap::from([("Aomine".to_string(), "青嶺酒造".to_string())]),
                    &BTreeMap::new(),
                )
                .unwrap()
                .unwrap();
            // Bake the alias into the image; the removal that follows
            // lives only in the WAL when the process dies.
            state.flush_dirty();
            assert_eq!(
                state
                    .remove_aliases(&state.id_of("sake"), &["Aomine".to_string()], &[])
                    .unwrap()
                    .unwrap(),
                1
            );
        }
        let reborn = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let aliases = reborn
            .read_context(&reborn.id_of("sake"), |context| {
                context.concept_aliases().len()
            })
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(aliases, 0, "the un-flushed removal must replay");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_does_not_double_apply_records_already_baked_into_the_image() {
        let dir = scratch_dir("wal-noreplay");
        let wal_file;
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            wal_file = wal_path(&dir, &state.stem_of("sake").unwrap());
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            let logged = fs::read(&wal_file).unwrap();
            assert!(!logged.is_empty());

            // The flush bakes the watermark into the image and
            // truncates the log ...
            assert_eq!(state.flush_dirty(), vec!["sake".to_string()]);
            assert_eq!(fs::metadata(&wal_file).unwrap().len(), 0);
            // ... so putting the pre-truncation bytes back simulates a
            // crash between the image rename and the truncate (or a
            // truncate that simply never ran).
            fs::write(&wal_file, logged).unwrap();
        }

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let (weight, count) = state
            .read_context(&state.id_of("sake"), |context| {
                let assoc = &context.query(Some("青嶺酒造"), Some("代表銘柄"), Some("青嶺"))[0];
                (assoc.weight, assoc.count)
            })
            .map_err(|_| "read")
            .unwrap();
        // A wrongly replayed record would double both sum and count,
        // leaving their ratio — weight — unchanged at 1.0; count is what
        // actually catches the double-apply the watermark exists to
        // prevent.
        assert_eq!(weight, 1.0);
        assert_eq!(count, 1);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn aliases_and_retractions_ride_the_wal_across_a_restart() {
        let dir = scratch_dir("wal-ops");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![
                        assoc_op("青嶺酒造", "仕込み水", "伏流水", 1.0, Some("第2段落")),
                        assoc_op("青嶺酒造", "仕込み水", "伏流水", 1.0, Some("第5段落")),
                    ],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state
                .add_aliases(
                    &state.id_of("sake"),
                    &BTreeMap::from([("Aomine".to_string(), "青嶺酒造".to_string())]),
                    &BTreeMap::new(),
                )
                .unwrap()
                .unwrap();
            let (touched, _) = state
                .retract_source(&state.id_of("sake"), "第5段落")
                .unwrap();
            assert_eq!(touched, 1);
            // No flush — every one of those op kinds must replay.
        }

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let matches = state
            .read_context(&state.id_of("sake"), |context| {
                context.query(Some("Aomine"), Some("仕込み水"), None)
            })
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(matches.len(), 1, "the alias entry point must replay");
        assert_eq!(matches[0].weight, 1.0, "the retraction must replay");

        let _ = fs::remove_dir_all(dir);
    }

    /// `apply_in_order` stops at the first rejection, but durability
    /// appends the whole batch to the WAL before `operate` even runs.
    /// Without trimming, the untried tail sits on disk indistinguishable
    /// from an applied record, and `ensure_hot`'s replay (`replay_op`,
    /// which continues past a rejection instead of stopping) would try
    /// it independently on the next cold load — applying an op the
    /// client was told never ran.
    #[test]
    fn replay_does_not_apply_ops_a_partial_batch_never_tried() {
        let dir = scratch_dir("wal-partial-tail");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state
                .add_aliases(
                    &state.id_of("sake"),
                    &BTreeMap::from([
                        ("Aomine".to_string(), "青嶺酒造".to_string()),
                        ("AomineShuzo".to_string(), "青嶺酒造".to_string()),
                    ]),
                    &BTreeMap::new(),
                )
                .unwrap()
                .unwrap();

            // A 3-op batch whose middle op is a guaranteed, deterministic
            // rejection (withdrawing an alias that was never registered):
            // `apply_in_order` applies "Aomine", stops at "NONEXISTENT",
            // and never even attempts "AomineShuzo".
            let outcome = state
                .remove_aliases(
                    &state.id_of("sake"),
                    &[
                        "Aomine".to_string(),
                        "NONEXISTENT".to_string(),
                        "AomineShuzo".to_string(),
                    ],
                    &[],
                )
                .unwrap();
            let partial = outcome.unwrap_err();
            assert_eq!(partial.applied, 1, "only the leading op ran");
            assert!(
                !partial.full,
                "an absent alias is a conflict, not a capacity error"
            );
            // No flush — the WAL, not the image, must carry this state
            // into the restart below.
        }

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let untried = state
            .read_context(&state.id_of("sake"), |context| {
                context.query(Some("AomineShuzo"), Some("代表銘柄"), None)
            })
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(
            untried.len(),
            1,
            "the untried alias must survive: the live batch never touched it, so replay must not either"
        );
        let removed = state
            .read_context(&state.id_of("sake"), |context| {
                context.query(Some("Aomine"), Some("代表銘柄"), None)
            })
            .map_err(|_| "read")
            .unwrap();
        assert!(
            removed.is_empty(),
            "the removal that did apply live must still hold after replay"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_wal_that_cannot_be_written_refuses_the_write() {
        let dir = scratch_dir("wal-refuse");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // A directory sitting where the log file belongs makes the
        // append fail deterministically.
        fs::create_dir_all(wal_path(&dir, &state.stem_of("sake").unwrap())).unwrap();

        let outcome = state.add_associations(
            &state.id_of("sake"),
            vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
            Deadline::unbounded(),
        );
        assert!(matches!(outcome, Err(AccessError::Unpersisted(_))));
        // Refused cleanly: nothing reached the graph.
        let count = state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(count, 0);

        let _ = fs::remove_dir_all(dir);
    }

    /// A failed append can itself leak complete bytes: the write
    /// landed, the sync failed, and the rollback truncate failed too
    /// (`append_batch`'s double-fault leftover). The client is told
    /// the write failed — but the record sits in the log looking
    /// exactly like an acknowledged one, and replay's later-wins
    /// seq-dedup only retires it if a LATER write to this `context`
    /// lands at the same seq before a crash. logged_write must not
    /// wait for either: the same immediate image flush the
    /// partial-apply faults get truncates the leaked tail right away.
    #[test]
    fn a_failed_append_that_leaked_bytes_does_not_replay_the_refused_write() {
        let dir = scratch_dir("wal-append-leak");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("青嶺酒造", "所在地", "京都", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();

            // Lay the double fault's on-disk leftover by hand: the
            // refused batch's record, complete and checksum-valid, at
            // exactly the seq the engine hands the next batch — while
            // the engine's own append (the injected failure below)
            // refuses without moving its bookkeeping, just as a
            // sync-then-rollback double failure leaves things.
            let path = wal_path(&dir, &state.stem_of("sake").unwrap());
            let (_, top) = wal::replay::<WalOp>(&path, 0).unwrap();
            let refused = assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None);
            wal::append_batch(&path, top + 1, &[WalOp::Associate(refused.clone())]).unwrap();

            wal::fail_appends_after(0);
            let outcome =
                state.add_associations(&state.id_of("sake"), vec![refused], Deadline::unbounded());
            assert!(matches!(outcome, Err(AccessError::Unpersisted(_))));
            // NO flush_dirty: dropping the state here is the crash.
        }

        let reborn = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let leaked = reborn
            .read_context(&reborn.id_of("sake"), |context| {
                context.query(Some("青嶺酒造"), Some("代表銘柄"), None)
            })
            .map_err(|_| "read")
            .unwrap();
        assert!(
            leaked.is_empty(),
            "a record leaked by the refused append must not replay as acknowledged: {leaked:?}"
        );
        let kept = reborn
            .read_context(&reborn.id_of("sake"), |context| {
                context.query(Some("青嶺酒造"), Some("所在地"), None)
            })
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(
            kept.len(),
            1,
            "the acknowledged write must survive the flush"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The same double fault with the rollback retry ALSO failing —
    /// the leaked record cannot be truncated away, so logged_write's
    /// fallback (the immediate image flush, whose own truncation
    /// retires the tail) is what must close the crash window.
    #[test]
    fn a_failed_append_whose_rollback_retry_also_fails_flushes_the_leak_away() {
        let dir = scratch_dir("wal-append-leak-stuck");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("青嶺酒造", "所在地", "京都", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();

            let path = wal_path(&dir, &state.stem_of("sake").unwrap());
            let (_, top) = wal::replay::<WalOp>(&path, 0).unwrap();
            let refused = assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None);
            wal::append_batch(&path, top + 1, &[WalOp::Associate(refused.clone())]).unwrap();

            wal::fail_appends_after(0);
            wal::fail_truncates_after(0);
            let outcome =
                state.add_associations(&state.id_of("sake"), vec![refused], Deadline::unbounded());
            assert!(matches!(outcome, Err(AccessError::Unpersisted(_))));
            // NO flush_dirty: dropping the state here is the crash.
        }

        let reborn = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let leaked = reborn
            .read_context(&reborn.id_of("sake"), |context| {
                context.query(Some("青嶺酒造"), Some("代表銘柄"), None)
            })
            .map_err(|_| "read")
            .unwrap();
        assert!(
            leaked.is_empty(),
            "a record leaked by the refused append must not replay as acknowledged: {leaked:?}"
        );
        let kept = reborn
            .read_context(&reborn.id_of("sake"), |context| {
                context.query(Some("青嶺酒造"), Some("所在地"), None)
            })
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(
            kept.len(),
            1,
            "the acknowledged write must survive the fallback flush"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn disabling_the_wal_restores_the_flush_window() {
        let dir = scratch_dir("wal-off");
        {
            let state = AppState::boot_with(
                dir.clone(),
                usize::MAX,
                None,
                BootOptions {
                    wal_enabled: false,
                    ..BootOptions::default()
                },
            )
            .unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            assert!(
                !wal_path(&dir, &state.stem_of("sake").unwrap()).exists(),
                "no log may be written when disabled"
            );
            // No flush: with the WAL off, this write is the accepted
            // crash casualty — exactly the pre-WAL posture.
        }

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let count = state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(count, 0);

        let _ = fs::remove_dir_all(dir);
    }

    /// With the WAL off, an entry's image is its ONLY durable home. A
    /// flush must therefore not clear `dirty` before it has published that
    /// image: if it did, an eviction racing the flush would read "clean",
    /// drop the hot `context` WITHOUT saving, and lose the acknowledged
    /// write outright. Two `contexts` thrash a one-byte budget — each write
    /// evicts the other while it is still dirty — as a flusher runs flat
    /// out, so staging (unlocked) and eviction interleave every which way.
    /// Every acknowledged write must still be readable, with no restart
    /// and no log to fall back on.
    #[test]
    fn a_flush_racing_an_eviction_loses_no_write_with_the_wal_off() {
        use std::thread;

        let dir = scratch_dir("flush-evict-race");
        let state = AppState::boot_with(
            dir.clone(),
            1, // one byte: only a single context stays resident at a time
            None,
            BootOptions {
                wal_enabled: false,
                ..BootOptions::default()
            },
        )
        .unwrap();
        for name in ["sake", "wine"] {
            state
                .create(name, ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
        }

        const WRITES: usize = 200;
        let writers: Vec<_> = ["sake", "wine"]
            .into_iter()
            .map(|name| {
                let state = state.clone();
                thread::spawn(move || {
                    for index in 0..WRITES {
                        state
                            .add_associations(
                                &state.id_of(name),
                                vec![assoc_op(&format!("s{index}"), "l", "o", 1.0, None)],
                                Deadline::unbounded(),
                            )
                            .unwrap()
                            .unwrap();
                    }
                })
            })
            .collect();
        while writers.iter().any(|writer| !writer.is_finished()) {
            state.flush_dirty();
        }
        for writer in writers {
            writer.join().unwrap();
        }

        // Whatever survives lives in the images the flushes and evictions
        // wrote — there is no WAL to replay. Every write must be there.
        for name in ["sake", "wine"] {
            let count = state
                .read_context(&state.id_of(name), |context| context.association_count())
                .map_err(|_| "read")
                .unwrap();
            assert_eq!(count, WRITES, "context '{name}' lost writes to the race");
        }

        let _ = fs::remove_dir_all(dir);
    }

    /// With the WAL on, a flush that staged its image before an eviction
    /// cooled the entry — then a later write reloaded it Hot again before
    /// the flush re-locked — used to pass both re-validation checks (slot
    /// is Hot again; eviction never bumped `image_generation`) and
    /// publish its stale snapshot, regressing the on-disk image past
    /// whatever the eviction had already persisted and truncated the WAL
    /// for. Driven directly (`flush_entry` and `evict_entry`, the same
    /// trick as the delete-race test above) instead of hoping a thrash
    /// loop stumbles into the exact interleaving: spinning on `flushing`
    /// forces the claim (and thus the snapshot the flush later
    /// republishes) to land before the write below — `thread::spawn`
    /// scheduling latency otherwise routinely loses that race to this
    /// thread's very next line, and a big seed keeps the flush busy
    /// serializing and staging afterward, which is what gives the write,
    /// the eviction, and the reload below the room to land before it
    /// re-locks to publish.
    #[test]
    fn an_eviction_racing_a_reload_and_a_stale_flush_never_regresses_the_image() {
        use std::thread;
        use std::time::{Duration, Instant};

        let dir = scratch_dir("evict-reload-flush-race");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        // Big enough that `flush_entry`'s serialize-under-lock and
        // stage-unlocked steps together take long enough for the write,
        // the direct eviction, and the reload below to all land before
        // it re-locks — with a tiny graph the flush publishes before any
        // of them get a look in, and the race never opens.
        let seed: Vec<_> = (0..50_000)
            .map(|index| {
                assoc_op(
                    &format!("seed-subject-{index}-xxxxxxxxxxxxxxxxxxxx"),
                    "seed-label-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
                    &format!("seed-object-{index}-xxxxxxxxxxxxxxxxxxxx"),
                    1.0,
                    None,
                )
            })
            .collect();
        state
            .add_associations(&state.id_of("sake"), seed, Deadline::unbounded())
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("sake").unwrap();
        let flusher = {
            let state = state.clone();
            let entry = Arc::clone(&entry);
            thread::spawn(move || state.flush_entry("sake", &entry))
        };
        // `flushing` only flips true once `flush_entry` has locked the
        // entry and entered its claim section, and only flips back at
        // the very end of the call — spinning on it here proves the
        // claim landed before we go on to write "b" below. Without this,
        // `thread::spawn` scheduling latency routinely lets that write
        // land first instead, folding "b" into the flush's own snapshot
        // and closing off the interleaving this test drives at.
        let spun_since = Instant::now();
        while !entry.flushing.load(Ordering::Relaxed) {
            assert!(
                spun_since.elapsed() < Duration::from_secs(5),
                "flusher never reached its claim section"
            );
            thread::yield_now();
        }
        // `flush_entry` claims (clears `dirty`) and serializes the seeded
        // image UNDER the entry lock before it stages unlocked, so this
        // call blocks until that claim is made — it cannot land before
        // the flush captured its (soon to be stale) snapshot.
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("b", "l", "o", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        // Queue the reload-triggering write on the entry lock now, right
        // as the eviction below begins — behind the eviction (which,
        // called directly here, reliably wins the very next acquisition
        // over a freshly spawned thread, the same head start `flushing`'s
        // spin-wait above relies on) but ahead of the flusher's own
        // re-lock attempt, which only comes later once its slower
        // `stage_bytes` finishes. Without this, the flusher — parked on
        // the lock since partway through the eviction below — is
        // `parking_lot`'s fairness-guaranteed next owner the instant the
        // eviction releases it, and it sees Cold (this write not yet
        // applied) instead of the reloaded Hot the bug needs.
        let reloader = {
            let state = state.clone();
            thread::spawn(move || {
                state.add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("c", "l", "o", 1.0, None)],
                    Deadline::unbounded(),
                )
            })
        };
        assert!(
            state.evict_entry("sake", &entry),
            "the write above must leave `sake` dirty and evictable"
        );
        reloader.join().unwrap().unwrap().unwrap();
        let published = flusher.join().unwrap();

        const EXPECTED: usize = 50_000 + 2; // the seed, plus "b" and "c"
        let live = state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(live, EXPECTED, "the race lost a write in memory");
        drop(state);

        let reborn = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let recovered = reborn
            .read_context(&reborn.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(
            recovered, EXPECTED,
            "a stale flush (published: {published}) regressed the image past \
             what the eviction had already made durable"
        );

        let _ = fs::remove_dir_all(dir);
    }

    fn change_every_sidecar_setting(state: &AppState, id: &str) {
        state
            .update_meta(
                id,
                Some("changed".to_string()),
                Some(true),
                Some(0.6),
                Some(0.7),
            )
            .unwrap()
            .unwrap();
        state.rename_context(id, "renamed").unwrap();
        let document = schema::SchemaDocument {
            record_type: schema::SchemaType::Schema,
            version: Some(crate::format::FORMAT_VERSION.to_string()),
            mode: schema::SchemaMode::Warn,
            closed_labels: false,
            types: BTreeMap::new(),
            relations: BTreeMap::new(),
        };
        state
            .put_schema(id, schema::install(document).unwrap())
            .unwrap()
            .unwrap();
    }

    fn assert_every_sidecar_setting_survives_a_restart(dir: &Path, id: &str) {
        let reborn = AppState::boot(dir.to_path_buf(), usize::MAX, None).unwrap();
        let row = reborn.directory_entry_by_id(id).unwrap();
        assert_eq!(row.description, "changed");
        assert!(row.pinned);
        assert_eq!(row.dice_floor, Some(0.6));
        assert_eq!(row.semantic_floor, Some(0.7));
        assert_eq!(row.name, "renamed");
        assert_eq!(row.schema_mode.as_deref(), Some("warn"));
        assert_eq!(row.revision.config, 2);
        assert_eq!(
            reborn
                .read_context(id, |context| context.association_count())
                .unwrap(),
            1
        );
    }

    #[test]
    fn settings_changed_while_a_flush_stages_its_image_survive_a_restart() {
        let dir = scratch_dir("flush-settings-race");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();
        dirty_write(&state, &id, "高瀬");
        let entry = state.lookup_id(&id).unwrap();

        arm_flush_staged_checkpoint({
            let (state, id) = (state.clone(), id.clone());
            move || change_every_sidecar_setting(&state, &id)
        });
        assert!(state.flush_entry("sake", &entry));

        drop((state, entry));
        assert_every_sidecar_setting_survives_a_restart(&dir, &id);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn settings_changed_during_a_flush_survive_when_only_its_sidecar_lands() {
        let dir = scratch_dir("flush-settings-race-image-lost");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();
        dirty_write(&state, &id, "高瀬");
        let entry = state.lookup_id(&id).unwrap();
        let image_before = fs::read(image_path(&dir, &id)).unwrap();

        arm_flush_staged_checkpoint({
            let (state, id) = (state.clone(), id.clone());
            move || {
                change_every_sidecar_setting(&state, &id);
                let sidecar_stage_and_commit = 2;
                crate::storage::fail_persistence_ops_after(sidecar_stage_and_commit);
            }
        });
        assert!(!state.flush_entry("sake", &entry));
        assert!(!crate::storage::clear_persistence_fault());
        assert_eq!(fs::read(image_path(&dir, &id)).unwrap(), image_before);
        assert_eq!(read_meta_file(&dir, &id).stats.associations, 1);

        drop((state, entry));
        assert_every_sidecar_setting_survives_a_restart(&dir, &id);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_context_compacted_while_a_flush_stages_its_image_keeps_the_compacted_image() {
        let dir = scratch_dir("flush-compaction-race");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();
        dirty_write(&state, &id, "高瀬");
        let entry = state.lookup_id(&id).unwrap();

        arm_flush_staged_checkpoint({
            let (state, id) = (state.clone(), id.clone());
            move || {
                dirty_write(&state, &id, "佐藤");
                state.compact_context(&id, Deadline::unbounded()).unwrap();
            }
        });
        assert!(!state.flush_entry("sake", &entry));

        drop((state, entry));
        let reborn = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert_eq!(objects(&reborn, &id), ["佐藤", "高瀬"]);
        let _ = fs::remove_dir_all(dir);
    }

    /// With the WAL off, a write landing between `flush_entry`'s
    /// staging snapshot and its publish used to make the sidecar's
    /// persisted `graph_revision` claim more than the published image
    /// actually holds — nothing else records that write (no WAL, and
    /// the image already staged) so a reload from this exact disk
    /// state would have no way to earn the credit the sidecar hands
    /// it. Driven directly (`flush_entry`, the same `flushing`-spin
    /// trick as the race test above) so the racing write reliably
    /// lands inside the staging window instead of hoping a thrash loop
    /// finds it.
    #[test]
    fn a_write_racing_a_wal_off_flushs_staging_window_does_not_inflate_the_persisted_revision() {
        use std::thread;
        use std::time::{Duration, Instant};

        let dir = scratch_dir("wal-off-revision-race");
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                wal_enabled: false,
                ..BootOptions::default()
            },
        )
        .unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        // Big enough that `flush_entry`'s serialize-under-lock and
        // stage-unlocked steps together take long enough for the
        // racing write below to land before it re-locks to publish —
        // see the eviction/reload race test above for why a tiny graph
        // never opens this window.
        let seed: Vec<_> = (0..50_000)
            .map(|index| {
                assoc_op(
                    &format!("seed-subject-{index}-xxxxxxxxxxxxxxxxxxxx"),
                    "seed-label-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
                    &format!("seed-object-{index}-xxxxxxxxxxxxxxxxxxxx"),
                    1.0,
                    None,
                )
            })
            .collect();
        const SEEDED: usize = 50_000;
        state
            .add_associations(&state.id_of("sake"), seed, Deadline::unbounded())
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("sake").unwrap();
        let flusher = {
            let state = state.clone();
            let entry = Arc::clone(&entry);
            thread::spawn(move || state.flush_entry("sake", &entry))
        };
        let spun_since = Instant::now();
        while !entry.flushing.load(Ordering::Relaxed) {
            assert!(
                spun_since.elapsed() < Duration::from_secs(5),
                "flusher never reached its claim section"
            );
            thread::yield_now();
        }
        // Lands after the flush's claim (watermark + staged revision
        // captured) but — thanks to the seed's size — well before it
        // re-locks to publish: exactly the window the fix closes.
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("racer", "l", "o", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        flusher.join().unwrap();

        let stem = state.stem_of("sake").unwrap();
        let sidecar = read_meta_file(&dir, &stem);
        let image_bytes = fs::read(image_path(&dir, &stem)).unwrap();
        let published_count = Context::from_bytes(&image_bytes)
            .unwrap()
            .association_count();
        assert_eq!(
            published_count, SEEDED,
            "the racing write must not have been staged into this flush's own image"
        );
        assert_eq!(
            sidecar.revision.graph as usize, published_count,
            "the sidecar's graph revision claims {} landed writes, but the published \
             image it sits beside only holds {published_count} — with the WAL off, \
             nothing else records the difference, so a reload from this exact disk \
             state can never earn the credit the sidecar hands it",
            sidecar.revision.graph,
        );

        drop(state);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn evict_entry_does_not_hold_the_entry_lock_across_its_serialize_and_fsync() {
        use std::thread;
        use std::time::{Duration, Instant};

        let dir = scratch_dir("evict-lock-free-io");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("big", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        // Big enough that flush_entry's stage (write + fsync) step, which
        // evict_entry now goes through instead of saving under its own
        // lock, takes long enough for the try_write below to land while
        // it's still in flight — with a tiny graph the flush publishes
        // before this thread gets a look in and the assertion proves
        // nothing either way.
        let seed: Vec<_> = (0..50_000)
            .map(|index| {
                assoc_op(
                    &format!("seed-subject-{index}-xxxxxxxxxxxxxxxxxxxx"),
                    "seed-label-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
                    &format!("seed-object-{index}-xxxxxxxxxxxxxxxxxxxx"),
                    1.0,
                    None,
                )
            })
            .collect();
        state
            .add_associations(&state.id_of("big"), seed, Deadline::unbounded())
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("big").unwrap();
        let evictor = {
            let state = state.clone();
            let entry = Arc::clone(&entry);
            thread::spawn(move || state.evict_entry("big", &entry))
        };
        // flush_entry's claim section sets `flushing` AND serializes the
        // graph (context.to_bytes()) before it releases the lock, so
        // spinning on `flushing` alone would just as often land while
        // the lock is still held for that serialize step. Poll instead:
        // the lock must open up SOME time before the evictor finishes —
        // that's the stage_bytes (write + fsync) window, exactly what
        // the old evict_entry held its own write lock across instead,
        // stalling every reader and writer of "big" for as long as the
        // serialize+fsync took.
        let poll_since = Instant::now();
        let mut saw_free_lock = false;
        while !evictor.is_finished() {
            if entry.inner.try_write().is_some() {
                saw_free_lock = true;
                break;
            }
            assert!(
                poll_since.elapsed() < Duration::from_secs(5),
                "evict_entry seems to hold the entry lock for the whole eviction"
            );
            thread::yield_now();
        }
        assert!(
            saw_free_lock,
            "evict_entry must not hold the entry lock across its serialize+fsync \
             (never observed it open up before the evictor finished — if this \
             gets flaky, grow the seed so eviction takes longer)"
        );

        assert!(
            evictor.join().unwrap(),
            "the seeded write must have been evictable"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_compaction_racing_a_periodic_flush_never_loses_the_image() {
        use std::thread;

        // `compact_context` swaps `slot` for a freshly rebuilt `Context`
        // while a `flush_dirty` tick may already be mid-stage for the
        // same entry (bytes read from the OLD `Context`, disk write in
        // flight, entry unlocked). `image_generation` is what lets that
        // flush's republish recognize the swap and back off instead of
        // overwriting the fresh image with the one it just replaced.
        // Hammering writes, compactions, and flush ticks on one context
        // concurrently gives that window many chances to open; without
        // the generation check this reliably drops associations from
        // the persisted image (a stale flush's snapshot predates them).
        let dir = scratch_dir("compact-flush-race");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        const ROUNDS: usize = 200;
        let writer = {
            let state = state.clone();
            thread::spawn(move || {
                for index in 0..ROUNDS {
                    state
                        .add_associations(
                            &state.id_of("sake"),
                            vec![assoc_op(&format!("s{index}"), "l", "o", 1.0, None)],
                            Deadline::unbounded(),
                        )
                        .unwrap()
                        .unwrap();
                }
            })
        };
        let compactor = {
            let state = state.clone();
            thread::spawn(move || {
                for _ in 0..ROUNDS {
                    let _ = state.compact_context(&state.id_of("sake"), Deadline::unbounded());
                }
            })
        };
        while !writer.is_finished() || !compactor.is_finished() {
            state.flush_dirty();
        }
        writer.join().unwrap();
        compactor.join().unwrap();

        let expected = state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(expected, ROUNDS, "the race lost associations in memory");
        // One uncontested flush so the last round's write or compaction
        // is guaranteed durable before the reboot below — the polling
        // loop above only guarantees eventual, not final, convergence.
        state.flush_dirty();
        drop(state);

        let reborn = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let recovered = reborn
            .read_context(&reborn.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(
            recovered, expected,
            "the race lost associations from the image"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// A flush has image stage/commit, sidecar stage/commit, and a WAL
    /// truncate. Fail each in turn: publish failures stay dirty and
    /// retry, while a truncate failure is harmless because the image
    /// watermark makes the retained log replay-inert.
    #[test]
    fn every_flush_persistence_failure_retries_or_replays_cleanly() {
        let mut exhausted = false;
        for failure in 0..16 {
            let dir = scratch_dir(&format!("flush-fault-{failure}"));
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

            fail_persistence_ops_after(failure);
            let first = state.flush_dirty();
            let past_end = clear_persistence_fault();
            if !first.iter().any(|name| name == "sake") {
                assert!(
                    state.flush_dirty().iter().any(|name| name == "sake"),
                    "dirty retry did not flush after failure at step {failure}"
                );
            }
            drop(state);

            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            assert_eq!(
                state
                    .read_context(&state.id_of("sake"), |context| context.association_count())
                    .unwrap(),
                1,
                "flush failure at step {failure} lost or duplicated the write"
            );
            drop(state);
            let _ = fs::remove_dir_all(&dir);

            if past_end {
                exhausted = true;
                break;
            }
        }
        assert!(exhausted, "flush exceeded the sweep bound");
    }

    /// #562 item 10: the one step of the sweep above (`failure == 3`)
    /// where `write_meta` has already landed a sidecar naming a NEW
    /// `graph_revision`/stats, and only the image's own
    /// `commit_staged` (the final rename) then fails — the exact
    /// composition the audit flagged as asserted but untested. Beyond
    /// what the sweep already checks (the write survives a reboot),
    /// this also pins the two signals a failed flush must leave
    /// behind: `record_flush(false)` (so `/health` reflects it) and
    /// `dirty` re-marked (so the periodic flusher retries without
    /// anyone asking it to).
    #[test]
    fn a_sidecar_published_ahead_of_a_failed_image_commit_still_replays_correctly() {
        let dir = scratch_dir("meta-ok-image-commit-fails");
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

        // Ops for this one dirty entry, in order: stage(image),
        // stage(meta), commit(meta) — write_meta complete — then
        // commit(image). Failing the 4th (index 3) hits exactly that
        // last one.
        fail_persistence_ops_after(3);
        let flushed = state.flush_dirty();
        let fault_was_reached = !clear_persistence_fault();
        assert!(
            fault_was_reached,
            "this flush has fewer than 4 persistence ops; the sweep above changed shape"
        );
        assert!(
            !flushed.contains(&"sake".to_string()),
            "a failed image commit must not report the context as flushed"
        );

        let entry = state.lookup_named("sake").unwrap();
        assert!(
            entry.dirty.load(Ordering::Relaxed),
            "a failed publish must re-mark the entry dirty for the next tick's retry"
        );
        assert!(
            rendered(&state).contains("taguru_flush_total{outcome=\"failed\"} 1"),
            "a failed publish must record_flush(false), the signal /health reads"
        );

        // No retry here — unlike the sweep above (which always
        // retries once before rebooting), this drops immediately: the
        // sidecar on disk already names the new `graph_revision` and
        // stats, the image next to it is still the OLD one, and the
        // WAL was never truncated (only the `Ok` branch does that).
        // Replay on the next boot must still reconstruct exactly what
        // the ahead-of-image sidecar already claims.
        drop(state);

        let reborn = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert_eq!(
            reborn
                .read_context(&reborn.id_of("sake"), |context| context.association_count())
                .unwrap(),
            1,
            "WAL replay must reconstruct what the ahead-of-image sidecar already claimed"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn budget_evicts_lru_and_reloads_transparently() {
        let dir = scratch_dir("evict");
        // A budget of one byte: at most the just-used context stays hot.
        let state = AppState::boot(dir.clone(), 1, None).unwrap();
        state
            .create("a", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .create("b", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        state
            .write_context("a", |context| {
                context.associate("私", "好き", "りんご", 1.0).unwrap();
            })
            .map_err(|_| "write")
            .unwrap();
        // Touching b evicts a (least recently used, and b is protected
        // as the context just used) — flushing a's dirty write first.
        state
            .read_context(&state.id_of("b"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        let loaded = loaded_map(&state);
        assert!(!loaded["a"], "a must be evicted");
        assert!(loaded["b"], "the just-used context must stay");

        // The evicted write must have survived the disk roundtrip.
        let recalled = state
            .read_context(&state.id_of("a"), |context| context.recall("私").len())
            .map_err(|_| "reload")
            .unwrap();
        assert_eq!(recalled, 1);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_second_eviction_of_the_same_entry_frees_nothing() {
        // Two concurrent budget sweeps can snapshot the same candidate;
        // the loser must report `false` so the caller does not subtract
        // the freed bytes from the residency estimate a second time.
        let dir = scratch_dir("double-evict");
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
        // The first eviction does the work and reports it.
        assert!(state.evict_entry("sake", &entry));
        // The second finds the slot cold and every cache already cleared,
        // so it frees nothing — and must say so.
        assert!(
            !state.evict_entry("sake", &entry),
            "a repeat eviction must not claim a second freeing"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// Unlike `write_context` above, `logged_write` appends the whole
    /// batch to the WAL *before* running `operate` — so a panic partway
    /// through the batch leaves the tail durably logged but (absent
    /// this recovery) never applied in memory and never marked `dirty`
    /// either, since the slot stayed Hot holding whatever `operate`
    /// half-finished. A closure that panics only *after* fully applying
    /// every op would not catch this: the in-memory state would already
    /// be complete and correct, panic or not. The real risk is the
    /// batch's untried tail — durably logged, silently missing from
    /// memory. Forcing the slot back to Cold on panic must make the
    /// very next access — no restart needed — rebuild from the image
    /// plus a WAL replay that reapplies that untried tail too.
    #[test]
    fn a_panic_inside_logged_write_forces_a_cold_reload_that_replays_the_wal() {
        let dir = scratch_dir("logged-write-panic-recovery");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();

        let ops = vec![
            WalOp::Associate(assoc_op(
                "青嶺酒造",
                "創業年",
                "1907年",
                1.0,
                Some("第1段落"),
            )),
            WalOp::Associate(assoc_op("青嶺酒造", "所在地", "灘", 1.0, Some("第2段落"))),
        ];

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            state.logged_write(
                &state.id_of("sake"),
                &ops,
                |context| {
                    // Only the first op of the batch applies before the
                    // simulated bug fires; the second is durably in the
                    // WAL (appended above, before `operate` ran) but
                    // never reaches memory here.
                    apply_op(context, &ops[0]).unwrap();
                    panic!("simulated failure partway through the batch");
                },
                applied_count,
            )
        }));
        assert!(
            panicked.is_err(),
            "the panic must propagate, not be swallowed"
        );

        let recalled = state
            .read_context(&state.id_of("sake"), |context| context.recall("青嶺酒造"))
            .expect("the context that panicked stays usable — the lock never poisoned");
        assert_eq!(
            recalled.len(),
            2,
            "both WAL-logged ops must survive the panic, in this same process, with \
             no restart — including the one `operate` never got to apply"
        );
        let objects: BTreeSet<&str> = recalled.iter().map(|fact| fact.object.as_str()).collect();
        assert_eq!(objects, BTreeSet::from(["1907年", "灘"]));

        let _ = fs::remove_dir_all(dir);
    }

    fn boot_capped(dir: &std::path::Path, wal_max_bytes: usize) -> AppState {
        AppState::boot_with(
            dir.to_path_buf(),
            usize::MAX,
            None,
            BootOptions {
                wal_max_bytes,
                ..BootOptions::default()
            },
        )
        .unwrap()
    }

    fn leave_an_unflushed_log(dir: &std::path::Path) -> String {
        let state = boot_capped(dir, 0);
        state.create("sake", ContextMeta::default()).unwrap();
        let id = state.id_of("sake");
        dirty_write(&state, &id, "高瀬");
        id
    }

    fn objects(state: &AppState, id: &str) -> Vec<String> {
        let mut objects: Vec<String> = state
            .read_context(id, |context| {
                context
                    .query_any(&[], &[], &[])
                    .into_iter()
                    .map(|association| association.object)
                    .collect()
            })
            .map_err(|_| "read")
            .unwrap();
        objects.sort();
        objects
    }

    #[test]
    fn a_restart_over_the_wal_cap_takes_the_first_write() {
        let dir = scratch_dir("wal-cap-restart");
        let id = leave_an_unflushed_log(&dir);

        let state = boot_capped(&dir, 1);
        dirty_write(&state, &id, "佐藤");
        assert_eq!(objects(&state, &id), ["佐藤", "高瀬"]);
        assert!(state.metrics().flush_is_healthy());
        drop(state);

        let state = boot_capped(&dir, 1);
        assert_eq!(objects(&state, &id), ["佐藤", "高瀬"]);
        assert!(
            state.retract_source(&id, "absent.md").is_ok(),
            "a retraction must be taken too"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_restart_over_the_wal_cap_recovers_once_the_log_can_be_emptied() {
        const OPS_BEFORE_THE_IMAGE_IS_SAVED: u32 = 0;
        const OPS_BEFORE_THE_LOG_IS_TRUNCATED: u32 = 4;
        for (ops_before_the_failure, image_saved) in [
            (OPS_BEFORE_THE_IMAGE_IS_SAVED, false),
            (OPS_BEFORE_THE_LOG_IS_TRUNCATED, true),
        ] {
            let dir = scratch_dir("wal-cap-restart-failing");
            let id = leave_an_unflushed_log(&dir);
            let state = boot_capped(&dir, 1);

            crate::storage::fail_persistence_ops_after(ops_before_the_failure);
            let refused = state.add_associations(
                &id,
                vec![assoc_op("青嶺酒造", "杜氏", "佐藤", 1.0, None)],
                Deadline::unbounded(),
            );
            assert!(!crate::storage::clear_persistence_fault());
            assert!(
                matches!(refused, Err(AccessError::Unpersisted(_))),
                "{refused:?}"
            );
            assert_eq!(state.metrics().flush_is_healthy(), image_saved);

            assert_eq!(state.flush_dirty(), ["sake"]);
            assert!(state.metrics().flush_is_healthy());
            dirty_write(&state, &id, "佐藤");
            assert_eq!(objects(&state, &id), ["佐藤", "高瀬"]);
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// `wal_max_bytes == 0` means the cap is OFF — the guard must read
    /// "a cap is declared AND the log is past it", never "the log is
    /// past zero" (which is every log, refusing every write).
    #[test]
    fn a_zero_wal_cap_disables_the_cap_instead_of_refusing_everything() {
        let dir = scratch_dir("wal-cap-off");
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                wal_max_bytes: 0,
                ..BootOptions::default()
            },
        )
        .unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let count = state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(count, 1);
        let _ = fs::remove_dir_all(dir);
    }

    /// A WAL reset that fails after the file already shrank (its
    /// `set_len` landed, its sync did not) leaves `wal_bytes` counting
    /// what is on disk — not the old length, which the next
    /// partial-apply rewind would land inside a fresh record.
    #[test]
    fn a_failed_wal_reset_recounts_the_bytes_on_disk() {
        let dir = scratch_dir("wal-reset-drift");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();
        let stem = state.stem_of("sake").unwrap();
        let path = wal_path(&dir, &stem);
        let mut inner = entry.inner.write();
        assert!(inner.wal_bytes > 0);

        // The shrink landed; the reset then reports failure.
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(0)
            .unwrap();
        crate::storage::fail_persistence_ops_after(0);
        state.truncate_wal("sake", &entry, &mut inner);
        assert!(
            !crate::storage::clear_persistence_fault(),
            "the injected reset failure must have fired"
        );
        assert_eq!(inner.wal_bytes, fs::metadata(&path).unwrap().len());
        drop(inner);
        let _ = fs::remove_dir_all(dir);
    }

    /// The partial-apply re-append must leave the WAL bookkeeping
    /// telling the truth: `wal_bytes` equal to the bytes actually on
    /// disk, and `wal_seq` advanced by exactly the applied prefix — a
    /// drifted seq collides with the next batch's records and replay's
    /// later-wins dedup silently drops acknowledged ops on restart.
    #[test]
    fn partial_apply_bookkeeping_matches_the_disk_and_survives_a_restart() {
        let dir = scratch_dir("wal-partial-books");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state
                .add_aliases(
                    &state.id_of("sake"),
                    &BTreeMap::from([
                        ("Aomine".to_string(), "青嶺酒造".to_string()),
                        ("AomineShuzo".to_string(), "青嶺酒造".to_string()),
                    ]),
                    &BTreeMap::new(),
                )
                .unwrap()
                .unwrap();

            let entry = state.lookup_named("sake").unwrap();
            let seq_before = entry.inner.read().wal_seq;

            // The deterministic partial batch the tail-replay test
            // uses: op 1 applies, op 2 refuses, op 3 goes untried.
            let outcome = state
                .remove_aliases(
                    &state.id_of("sake"),
                    &[
                        "Aomine".to_string(),
                        "NONEXISTENT".to_string(),
                        "AomineShuzo".to_string(),
                    ],
                    &[],
                )
                .unwrap();
            assert_eq!(outcome.unwrap_err().applied, 1);

            let inner = entry.inner.read();
            assert_eq!(
                inner.wal_seq,
                seq_before + 1,
                "the seq must advance by exactly the applied prefix — too high \
                 dodges the collision the restart below would catch"
            );
            let books = inner.wal_bytes;
            drop(inner);
            let on_disk = fs::metadata(wal_path(&dir, &state.stem_of("sake").unwrap()))
                .unwrap()
                .len();
            assert_eq!(
                books, on_disk,
                "wal_bytes must equal the re-appended file's real size"
            );

            // A further write rides the corrected seq; no flush — the
            // WAL alone must carry all of it through the restart.
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("高瀬", "出身", "南部杜氏", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
        }

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let removed = state
            .read_context(&state.id_of("sake"), |context| {
                context.query(Some("Aomine"), Some("代表銘柄"), None)
            })
            .map_err(|_| "read")
            .unwrap();
        assert!(removed.is_empty(), "the applied removal must replay");
        let untried = state
            .read_context(&state.id_of("sake"), |context| {
                context.query(Some("AomineShuzo"), Some("代表銘柄"), None)
            })
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(untried.len(), 1, "the untried alias must survive");
        let later = state
            .read_context(&state.id_of("sake"), |context| {
                context.query(Some("高瀬"), Some("出身"), None)
            })
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(
            later.len(),
            1,
            "the write after the partial batch must not collide with its seqs"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The storage-quota "used" is the exact five-lane sum — image,
    /// passages snapshot, sidecars, graph WAL, passages log — pinned
    /// here with every lane nonzero against a hand-computed total, so
    /// no term can silently drop out of (or multiply into) the gate.
    /// Also pins that `ContextGaugeRow::disk_total_bytes` (the
    /// `crate::metrics` copy of the same five-lane sum,
    /// `ContextDiskUsage`'s doc explains why it's a second
    /// independent computation, not a shared helper) agrees with this
    /// one exactly, for the same `context`.
    #[test]
    fn storage_quota_used_is_the_exact_five_lane_sum() {
        let dir = scratch_dir("quota-five-lanes");
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let embedder = Some(std::sync::Arc::new(
                crate::registry::test_support::MockEmbeddings::fruity(&calls),
            )
                as std::sync::Arc<dyn crate::embedding::EmbeddingProvider>);
            let state = AppState::boot(dir.clone(), usize::MAX, embedder).unwrap();
            state
                .create_if_absent(&test_id("sake"), "sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state.flush_dirty();
            state
                .refresh_embeddings(&state.id_of("sake"), Deadline::unbounded())
                .unwrap()
                .unwrap();
            let mut passages = BTreeMap::new();
            passages.insert("第1章".to_string(), "杜氏は高瀬である。".to_string());
            state
                .store_passages(&state.id_of("sake"), plain(passages))
                .unwrap()
                .unwrap();
            // Evict once: the passage log compacts into a snapshot
            // (the passages lane), and the sidecars land on disk.
            let entry = state.lookup_named("sake").unwrap();
            state.evict_entry("sake", &entry);
            // Fresh pending bytes in both live lanes, left unflushed.
            let mut more = BTreeMap::new();
            more.insert("第2章".to_string(), "仕込み水は伏流水。".to_string());
            state
                .store_passages(&state.id_of("sake"), plain(more))
                .unwrap()
                .unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("高瀬", "出身", "南部杜氏", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
        }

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
                per_context_metrics: PerContextMetrics::All,
                ..BootOptions::default()
            },
        )
        .unwrap();
        let entry = state.lookup_named("sake").unwrap();
        let disk = *entry.disk.lock();
        let inner = entry.inner.read();
        let passages_wal = entry
            .passages
            .lock()
            .as_ref()
            .map(|store| store.pending_log_bytes())
            .unwrap_or(inner.passages_wal_bytes);
        for (lane, bytes) in [
            ("image", disk.image_bytes),
            ("passages", disk.passages_bytes),
            ("sidecar", disk.sidecar_bytes),
            ("wal", inner.wal_bytes),
            ("passages_wal", passages_wal),
        ] {
            assert!(bytes > 1, "the {lane} lane must be nonzero for this pin");
        }
        let expected = disk.image_bytes
            + disk.passages_bytes
            + disk.sidecar_bytes
            + inner.wal_bytes
            + passages_wal;
        assert_eq!(
            state.storage_quota_excess(&inner, &entry),
            Some((expected, 1)),
            "used must be the exact five-lane sum"
        );
        drop(inner);

        let row = state
            .gauge_snapshot()
            .per_context
            .into_iter()
            .find(|row| row.name == "sake")
            .expect("per-context rows are on");
        assert_eq!(
            row.disk_total_bytes(),
            expected,
            "the gauge row's independently-summed five-lane total must \
             agree with the quota gate's"
        );

        let _ = fs::remove_dir_all(dir);
    }

    fn boot_with_storage_ceiling(dir: &Path, storage_bytes: u64) -> AppState {
        AppState::boot_with(
            dir.to_path_buf(),
            usize::MAX,
            None,
            BootOptions {
                context_quotas: HashMap::from([(
                    test_id("sake"),
                    ContextQuota {
                        storage_bytes: Some(storage_bytes),
                        cache_bytes: None,
                    },
                )]),
                ..BootOptions::default()
            },
        )
        .unwrap()
    }

    fn boot_shipping_with_storage_ceiling(
        dir: &Path,
        storage_bytes: u64,
    ) -> (AppState, Arc<crate::ship::ShipProgress>) {
        let ship_progress = Arc::new(crate::ship::ShipProgress::new(0));
        let quota = ContextQuota {
            storage_bytes: Some(storage_bytes),
            cache_bytes: None,
        };
        let options = BootOptions {
            ship_progress: Some(Arc::clone(&ship_progress)),
            context_quotas: HashMap::from([(test_id("sake"), quota)]),
            ..BootOptions::default()
        };
        let state = AppState::boot_with(dir.to_path_buf(), usize::MAX, None, options).unwrap();
        (state, ship_progress)
    }

    fn create_sake_with_one_association(state: &AppState) {
        state
            .create_if_absent(&test_id("sake"), "sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
    }

    fn leave_an_unflushed_log_larger_than_its_graph(dir: &Path) -> u64 {
        let state = boot_with_storage_ceiling(dir, u64::MAX);
        create_sake_with_one_association(&state);
        let id = state.id_of("sake");
        state
            .store_passages(&id, plain(BTreeMap::from([("a.md".into(), "蔵。".into())])))
            .unwrap()
            .unwrap();
        for _ in 0..100 {
            dirty_write(&state, &id, "高瀬");
        }
        file_len(wal_path(dir, &id))
    }

    type Admitted = fn(&AppState, &str) -> bool;

    fn growth_gates() -> [(&'static str, Admitted); 4] {
        [
            ("associations", |state, id| {
                let op = assoc_op("青嶺酒造", "杜氏", "佐藤", 1.0, None);
                matches!(
                    state.add_associations(id, vec![op], Deadline::unbounded()),
                    Ok(Ok(_))
                )
            }),
            ("batch", |state, id| {
                state.storage_quota_refusal(id).is_none()
            }),
            ("passages", |state, id| {
                let passage = plain(BTreeMap::from([("b.md".into(), "酒。".into())]));
                matches!(state.store_passages(id, passage), Some(Ok(_)))
            }),
            ("annotation", |state, id| {
                matches!(
                    state.annotate(id, "a.md", None, "古い。".to_string(), None),
                    Some(Ok(_))
                )
            }),
        ]
    }

    #[test]
    fn a_restart_over_the_storage_quota_admits_growth_the_emptied_log_makes_room_for() {
        for (gate, admitted) in growth_gates() {
            let dir = scratch_dir(&format!("quota-restart-{gate}"));
            let ceiling = leave_an_unflushed_log_larger_than_its_graph(&dir);
            let state = boot_with_storage_ceiling(&dir, ceiling);
            let id = state.id_of("sake");

            assert!(admitted(&state, &id), "{gate}");

            assert!(file_len(wal_path(&dir, &id)) < ceiling, "{gate}");
            assert!(state.metrics().flush_is_healthy(), "{gate}");
            drop(state);
            let state = boot_with_storage_ceiling(&dir, ceiling);
            assert!(
                objects(&state, &id).contains(&"高瀬".to_string()),
                "{gate}: the emptied log's writes must be in the image"
            );
            let _ = fs::remove_dir_all(dir);
        }
    }

    fn leave_a_passage_log_larger_than_its_passages(dir: &Path) -> u64 {
        let state = boot_with_storage_ceiling(dir, u64::MAX);
        create_sake_with_one_association(&state);
        let id = state.id_of("sake");
        for _ in 0..100 {
            let passage = plain(BTreeMap::from([("a.md".into(), "蔵の記録。".into())]));
            state.store_passages(&id, passage).unwrap().unwrap();
        }
        state.flush_dirty();
        file_len(passages_wal_path(dir, &id))
    }

    #[test]
    fn a_passage_log_over_the_storage_quota_is_compacted_before_growth_is_judged() {
        for (gate, admitted) in growth_gates() {
            let dir = scratch_dir(&format!("quota-passage-log-{gate}"));
            let ceiling = leave_a_passage_log_larger_than_its_passages(&dir);
            let state = boot_with_storage_ceiling(&dir, ceiling);
            let id = state.id_of("sake");

            assert!(admitted(&state, &id), "{gate}");

            assert!(file_len(passages_wal_path(&dir, &id)) < ceiling, "{gate}");
            drop(state);
            let state = boot_with_storage_ceiling(&dir, ceiling);
            let (found, missing, _) = state
                .lookup_passages(&id, &["a.md".to_string()])
                .unwrap()
                .unwrap();
            assert_eq!(found["a.md"], "蔵の記録。", "{gate}");
            assert!(missing.is_empty(), "{gate}");
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_retraction_over_the_storage_quota_leaves_the_passage_log_alone() {
        let dir = scratch_dir("quota-passage-log-retraction");
        let ceiling = leave_a_passage_log_larger_than_its_passages(&dir);
        let state = boot_with_storage_ceiling(&dir, ceiling);
        let id = state.id_of("sake");

        state
            .retract_association(&id, "蔵", "杜氏", "高瀬")
            .unwrap();

        assert_eq!(file_len(passages_wal_path(&dir, &id)), ceiling);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_refusal_without_a_passage_log_to_compact_does_not_load_the_passages() {
        let dir = scratch_dir("quota-no-passage-log");
        leave_a_passage_log_larger_than_its_passages(&dir);
        {
            let state = boot_with_storage_ceiling(&dir, 1);
            assert!(state.storage_quota_refusal(&state.id_of("sake")).is_some());
        }
        let state = boot_with_storage_ceiling(&dir, 1);
        let id = state.id_of("sake");
        assert_eq!(file_len(passages_wal_path(&dir, &id)), 0);

        assert!(state.storage_quota_refusal(&id).is_some());

        let entry = state.lookup_id(&id).unwrap();
        assert_eq!(entry.passages_footprint(), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_passage_log_over_the_storage_quota_that_cannot_be_compacted_refuses_growth() {
        let dir = scratch_dir("quota-passage-log-failing");
        let ceiling = leave_a_passage_log_larger_than_its_passages(&dir);
        let state = boot_with_storage_ceiling(&dir, ceiling);
        let id = state.id_of("sake");

        crate::storage::fail_persistence_ops_after(0);
        let refusal = state.storage_quota_refusal(&id);
        assert!(!crate::storage::clear_persistence_fault());

        assert!(refusal.is_some());
        assert_eq!(file_len(passages_wal_path(&dir, &id)), ceiling);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_restart_over_the_storage_quota_recovers_once_the_log_can_be_emptied() {
        const OPS_BEFORE_THE_IMAGE_IS_SAVED: u32 = 0;
        const OPS_BEFORE_THE_LOG_IS_TRUNCATED: u32 = 4;
        for (ops_before_the_failure, image_saved) in [
            (OPS_BEFORE_THE_IMAGE_IS_SAVED, false),
            (OPS_BEFORE_THE_LOG_IS_TRUNCATED, true),
        ] {
            let dir = scratch_dir("quota-restart-failing");
            let ceiling = leave_an_unflushed_log_larger_than_its_graph(&dir);
            let state = boot_with_storage_ceiling(&dir, ceiling);
            let id = state.id_of("sake");

            crate::storage::fail_persistence_ops_after(ops_before_the_failure);
            let refusal = state.storage_quota_refusal(&id);
            assert!(!crate::storage::clear_persistence_fault());
            assert!(refusal.is_some());
            assert_eq!(state.metrics().flush_is_healthy(), image_saved);

            assert_eq!(state.flush_dirty(), ["sake"]);
            assert!(state.metrics().flush_is_healthy());
            dirty_write(&state, &id, "佐藤");
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_log_over_the_storage_quota_is_emptied_once_it_has_been_shipped() {
        let dir = scratch_dir("quota-restart-shipping");
        let ceiling = leave_an_unflushed_log_larger_than_its_graph(&dir);
        let (state, ship_progress) = boot_shipping_with_storage_ceiling(&dir, ceiling);
        let id = state.id_of("sake");
        let image = || fs::read(image_path(&dir, &id)).unwrap();
        let image_before = image();
        let entry = state.lookup_id(&id).unwrap();
        let is_loaded = || matches!(entry.inner.read().slot, Slot::Hot(_));
        let last_touch = || entry.last_touch.load(Ordering::Relaxed);

        assert!(state.storage_quota_refusal(&id).is_some());
        assert!(!is_loaded(), "nothing has shipped: a load would be wasted");

        let wal = wal_path(&dir, &id);
        ship_progress.note_shipped(&wal, state.incarnation_of(&id), 1);
        let touched_before = last_touch();
        assert!(state.storage_quota_refusal(&id).is_some());
        assert!(is_loaded());
        assert!(
            last_touch() > touched_before,
            "the graph a gate loaded must not be the next one evicted"
        );
        assert_eq!(state.flush_dirty(), Vec::<String>::new());
        assert_eq!(file_len(wal_path(&dir, &id)), ceiling);
        assert!(
            image() == image_before,
            "a deferred reset must save nothing"
        );

        ship_progress.note_shipped(&wal, state.incarnation_of(&id), u64::MAX);
        dirty_write(&state, &id, "佐藤");
        assert!(image() != image_before);
        assert!(file_len(wal) < ceiling);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_shipped_log_that_ends_before_its_images_watermark_is_emptied_over_the_storage_quota() {
        let dir = scratch_dir("quota-restart-log-behind-image");
        let ceiling = leave_an_unflushed_log_larger_than_its_graph(&dir);
        let state = boot_with_storage_ceiling(&dir, u64::MAX);
        let id = state.id_of("sake");
        let wal = wal_path(&dir, &id);
        let shorter_log = fs::read(&wal).unwrap();
        dirty_write(&state, &id, "佐藤");
        let watermark = state.lookup_id(&id).unwrap().inner.read().wal_seq - 1;
        state.flush_dirty();
        drop(state);
        fs::write(&wal, shorter_log).unwrap();

        let (state, ship_progress) = boot_shipping_with_storage_ceiling(&dir, ceiling);
        ship_progress.note_shipped(&wal, state.incarnation_of(&id), watermark - 2);
        assert!(state.storage_quota_refusal(&id).is_some());
        ship_progress.note_shipped(&wal, state.incarnation_of(&id), watermark - 1);
        dirty_write(&state, &id, "鈴木");
        assert!(file_len(wal) < ceiling);
        assert_eq!(objects(&state, &id), ["佐藤", "鈴木", "高瀬", "高瀬"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_context_whose_image_alone_is_over_the_storage_quota_stays_refused_after_a_restart() {
        let dir = scratch_dir("quota-restart-still-over");
        leave_an_unflushed_log_larger_than_its_graph(&dir);
        let state = boot_with_storage_ceiling(&dir, 1);
        let id = state.id_of("sake");

        let refusal = state.storage_quota_refusal(&id);

        assert_eq!(file_len(wal_path(&dir, &id)), 0);
        let family = fs::read_dir(&dir)
            .unwrap()
            .map(|file| file.unwrap())
            .filter(|file| file.file_name().to_string_lossy().starts_with(&id))
            .map(|file| file.metadata().unwrap().len())
            .sum();
        assert_eq!(refusal, Some((family, 1)));
        assert_eq!(state.flush_dirty(), Vec::<String>::new());
        let _ = fs::remove_dir_all(dir);
    }

    fn used_storage(state: &AppState) -> u64 {
        state
            .storage_quota_refusal(&state.id_of("sake"))
            .map_or(0, |(used, _)| used)
    }

    fn file_len(path: PathBuf) -> u64 {
        fs::metadata(path).map_or(0, |meta| meta.len())
    }

    #[test]
    fn storage_quota_counts_a_flushed_image_before_the_sweep_ends() {
        let dir = scratch_dir("quota-mid-sweep");
        let state = boot_with_storage_ceiling(&dir, 1);
        create_sake_with_one_association(&state);
        let entry = state.lookup_named("sake").unwrap();
        let stem = state.stem_of("sake").unwrap();

        assert!(state.flush_entry("sake", &entry));

        assert_eq!(file_len(wal_path(&dir, &stem)), 0);
        assert_eq!(
            used_storage(&state),
            file_len(image_path(&dir, &stem)) + file_len(meta_path(&dir, &stem)),
        );
        assert!(matches!(
            state.add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            ),
            Err(AccessError::QuotaExceeded(_))
        ));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    #[cfg(unix)]
    fn storage_quota_counts_a_flushed_image_when_a_sidecar_stat_fails() {
        let dir = scratch_dir("quota-sidecar-stat-failure");
        let state = boot_with_storage_ceiling(&dir, 1);
        create_sake_with_one_association(&state);
        let entry = state.lookup_named("sake").unwrap();
        let stem = state.stem_of("sake").unwrap();
        let schema = schema_path(&dir, &stem);
        std::os::unix::fs::symlink(&schema, &schema).unwrap();

        assert!(state.flush_entry("sake", &entry));

        assert_eq!(file_len(wal_path(&dir, &stem)), 0);
        let image = file_len(image_path(&dir, &stem));
        assert!(image > 0);
        assert_eq!(used_storage(&state), image);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    #[cfg(unix)]
    fn the_wal_is_kept_while_the_image_size_cannot_be_read() {
        let dir = scratch_dir("quota-image-stat-failure");
        let state = boot_with_storage_ceiling(&dir, 1);
        create_sake_with_one_association(&state);
        let entry = state.lookup_named("sake").unwrap();
        let stem = state.stem_of("sake").unwrap();
        let image = image_path(&dir, &stem);
        let _ = fs::remove_file(&image);
        std::os::unix::fs::symlink(&image, &image).unwrap();
        let logged = file_len(wal_path(&dir, &stem));
        assert!(logged > 0);

        state.truncate_wal("sake", &entry, &mut entry.inner.write());

        assert_eq!(file_len(wal_path(&dir, &stem)), logged);
        assert!(used_storage(&state) >= logged);

        fs::remove_file(&image).unwrap();
        assert!(state.flush_entry("sake", &entry));
        assert_eq!(file_len(wal_path(&dir, &stem)), 0);
        assert!(used_storage(&state) >= file_len(image));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn storage_quota_counts_an_image_saved_by_compaction_or_eviction() {
        for (tag, publish) in [
            (
                "compact",
                (|state, _| {
                    state
                        .compact_context(&state.id_of("sake"), Deadline::unbounded())
                        .map_err(|_| "compact")
                        .unwrap();
                }) as fn(&AppState, &Entry),
            ),
            ("evict-fallback", |state, entry| {
                entry.flushing.store(true, Ordering::Relaxed);
                assert!(state.evict_entry("sake", entry));
                entry.flushing.store(false, Ordering::Relaxed);
            }),
        ] {
            let dir = scratch_dir(&format!("quota-{tag}"));
            let state = boot_with_storage_ceiling(&dir, 1);
            create_sake_with_one_association(&state);
            let entry = state.lookup_named("sake").unwrap();
            let stem = state.stem_of("sake").unwrap();

            publish(&state, &entry);

            assert_eq!(file_len(wal_path(&dir, &stem)), 0, "{tag}");
            assert_eq!(
                used_storage(&state),
                file_len(image_path(&dir, &stem)) + file_len(meta_path(&dir, &stem)),
                "{tag}"
            );
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn storage_quota_counts_passages_moved_into_the_snapshot() {
        let dir = scratch_dir("quota-passages-moved");
        let state = boot_with_storage_ceiling(&dir, 1);
        state
            .create_if_absent(&test_id("sake"), "sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .store_passages(
                &state.id_of("sake"),
                plain(BTreeMap::from([(
                    "第1章".to_string(),
                    "杜氏は高瀬である。".to_string(),
                )])),
            )
            .unwrap()
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();
        let stem = state.stem_of("sake").unwrap();
        let snapshot = || file_len(passages_path(&dir, &stem));
        assert_eq!(snapshot(), 0);

        let store = state.entry_passages(&entry, &stem).unwrap();
        store.compact().unwrap();
        assert!(snapshot() > 0);
        assert_eq!(file_len(passages_wal_path(&dir, &stem)), 0);
        assert_eq!(used_storage(&state), snapshot(), "resident store");

        store
            .store(plain(BTreeMap::from([(
                "第2章".to_string(),
                "代表銘柄は青嶺である。".to_string(),
            )])))
            .unwrap();
        drop(store);
        assert!(file_len(passages_wal_path(&dir, &stem)) > 0);
        let before = snapshot();
        assert!(state.evict_entry("sake", &entry));
        assert!(entry.passages.lock().is_none());
        assert_eq!(file_len(passages_wal_path(&dir, &stem)), 0);
        assert!(snapshot() > before);
        assert_eq!(used_storage(&state), snapshot(), "evicted store");
        let _ = fs::remove_dir_all(dir);
    }

    /// A failed append that never created the log file has leaked
    /// nothing: the rollback's NotFound is the CLEAN outcome, and must
    /// not trigger the recovery flush the genuinely-leaky faults get.
    #[test]
    fn a_failed_append_with_no_log_file_skips_the_recovery_flush() {
        let dir = scratch_dir("wal-append-notfound");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        assert!(
            !wal_path(&dir, &state.stem_of("sake").unwrap()).exists(),
            "no write has landed; the log must not exist yet"
        );
        let flushes_before = rendered(&state)
            .lines()
            .filter(|line| line.starts_with("taguru_flush_total"))
            .map(String::from)
            .collect::<Vec<_>>();

        // The injected failure fires before any I/O: the append fails
        // with the file still absent, so the rollback truncate lands
        // exactly on the NotFound arm.
        wal::fail_appends_after(0);
        let outcome = state.add_associations(
            &state.id_of("sake"),
            vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
            Deadline::unbounded(),
        );
        assert!(matches!(outcome, Err(AccessError::Unpersisted(_))));

        let flushes_after = rendered(&state)
            .lines()
            .filter(|line| line.starts_with("taguru_flush_total"))
            .map(String::from)
            .collect::<Vec<_>>();
        assert_eq!(
            flushes_before, flushes_after,
            "a leak-free refusal must not spend a recovery flush"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The eviction-save watermark is `wal_seq - 1` — the last seq the
    /// image actually covers. One higher and the NEXT write's record is
    /// born replay-inert: present in the log, skipped on restart, the
    /// acknowledged write silently gone.
    #[test]
    fn a_write_after_an_eviction_save_survives_a_restart() {
        let dir = scratch_dir("evict-watermark");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            // A rival flush "in flight" (the claim flag, set by hand)
            // makes the eviction's out-of-lock flush attempts no-ops,
            // forcing the LOCK-HELD fallback save — the path that
            // stamps the watermark itself and truncates the log.
            let entry = state.lookup_named("sake").unwrap();
            entry.flushing.store(true, Ordering::Relaxed);
            assert!(state.evict_entry("sake", &entry));
            entry.flushing.store(false, Ordering::Relaxed);
            // The next write's seq is the first one PAST the image.
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("高瀬", "出身", "南部杜氏", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            // No flush: only the WAL carries the second write.
        }

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let survived = state
            .read_context(&state.id_of("sake"), |context| {
                context.query(Some("高瀬"), Some("出身"), None)
            })
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(
            survived.len(),
            1,
            "the post-eviction write must replay; an over-claimed watermark eats it"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// `evict_entry`'s pinned re-check under its own lock (`inner.meta.pinned`,
    /// distinct from the sweep-level filter in `enforce_budget`) has no
    /// test: a caller's snapshot can predate a pin that lands before
    /// `evict_entry` actually takes the lock. Simulated directly —
    /// grab the handle first, pin afterward, then call `evict_entry`.
    #[test]
    fn evict_entry_re_checks_pinned_under_its_own_lock() {
        let dir = scratch_dir("evict-pinned-race");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("sake").unwrap();
        state
            .update_meta(&state.id_of("sake"), None, Some(true), None, None)
            .unwrap()
            .unwrap();

        assert!(
            !state.evict_entry("sake", &entry),
            "a pin recorded after the caller's own snapshot must still be honored"
        );
        assert!(
            state.directory_entry("sake").unwrap().loaded,
            "the re-checked pin must leave the context resident"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// `evict_entry`'s lock-held fallback save (reached when a rival
    /// flush is already mid-flight, per the function's own doc) has no
    /// failure test — `a_write_after_an_eviction_save_survives_a_restart`
    /// above reaches the same fallback but its save always succeeds.
    /// Same `entry.flushing` trick to force the fallback, plus the
    /// persistence fault injector aimed at the very first op it
    /// reaches: with nothing else dirty (no BM25 index), the
    /// out-of-lock `flush_bm25`/`flush_entry` attempts consume no
    /// persistence ops at all, so `fail_persistence_ops_after(0)`
    /// lands squarely inside the lock-held `save_files` call.
    #[test]
    fn evict_entry_stays_resident_when_the_lock_held_fallback_save_fails() {
        let dir = scratch_dir("evict-lock-held-save-fault");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("sake").unwrap();
        entry.flushing.store(true, Ordering::Relaxed);

        fail_persistence_ops_after(0);
        let freed = state.evict_entry("sake", &entry);
        entry.flushing.store(false, Ordering::Relaxed);
        assert!(
            !clear_persistence_fault(),
            "sanity: the injected failure must land inside the lock-held save_files call"
        );
        assert!(
            !freed,
            "a failed eviction save must keep the context resident"
        );
        assert!(
            state.directory_entry("sake").unwrap().loaded,
            "the context must stay hot, not lose its writes"
        );
        assert!(
            rendered(&state).contains("taguru_cache_evictions_total{outcome=\"failed\"} 1"),
            "the failure must be counted"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// On a replica the tailer owns every on-disk file: an eviction
    /// that finds a locally-built (dirty) BM25 index must drop it
    /// WITHOUT persisting — writing the sidecar would race the files
    /// the manifest owns.
    #[test]
    fn a_replica_eviction_drops_a_dirty_bm25_index_without_writing_it() {
        let dir = scratch_dir("replica-bm25");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            let mut passages = BTreeMap::new();
            passages.insert("第1章".to_string(), "杜氏は高瀬である。".to_string());
            state
                .store_passages(&state.id_of("sake"), plain(passages))
                .unwrap()
                .unwrap();
            state.flush_dirty();
            // No search here: the BM25 sidecar must not exist yet.
        }
        assert!(!bm25_path(&dir, &stem_on_disk(&dir, "sake")).exists());

        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                replica: Some(std::sync::Arc::new(crate::replica::ReplicaInfo::new(None))),
                ..BootOptions::default()
            },
        )
        .unwrap();
        state
            .search_passages(
                &state.id_of("sake"),
                "杜氏",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();
        assert!(
            entry.bm25_dirty.load(Ordering::Relaxed),
            "the search built the index locally; it is dirty by construction"
        );
        state.evict_entry("sake", &entry);
        assert!(
            !bm25_path(&dir, &state.stem_of("sake").unwrap()).exists(),
            "a replica must never write the sidecar the manifest owns"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_replica_flush_does_not_write_vectors_it_still_owes_the_disk() {
        let dir = scratch_dir("replica-owed-vectors");
        let options = BootOptions {
            replica: Some(Arc::new(crate::replica::ReplicaInfo::new(None))),
            ..BootOptions::default()
        };
        let state = AppState::boot_with(dir.clone(), usize::MAX, None, options).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();
        let entry = state.lookup_id(&id).unwrap();
        entry
            .vectors_save
            .publish(&entry.vectors, VectorStore::default(), true, |_| {
                Err(io::Error::other("disk full"))
            })
            .unwrap_err();
        assert!(entry.vectors_save.is_owed());

        state.flush_dirty();

        assert!(!vectors_path(&dir, &id).exists());
        let _ = fs::remove_dir_all(dir);
    }

    /// The budget gate's cheap path: off the 64th operation, an
    /// under-budget estimate skips the sweep entirely — pinned by
    /// poking the estimate and observing the sweep would have
    /// reconciled it.
    #[test]
    fn the_budget_gate_skips_the_sweep_off_the_reconciliation_beat() {
        let dir = scratch_dir("budget-gate-skip");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // Consume op 0 (a multiple of 64: it always sweeps).
        state.enforce_budget("sake");
        // Poke a sentinel the next sweep would overwrite …
        state.0.resident_estimate.store(-42, Ordering::Relaxed);
        // … and take the off-beat, under-budget path: op 1.
        state.enforce_budget("sake");
        assert_eq!(
            state.0.resident_estimate.load(Ordering::Relaxed),
            -42,
            "the off-beat under-budget call must not run the sweep"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The sweep's residency total is the exact five-term sum — hot
    /// graph plus the four cached stores — pinned against a
    /// hand-computed total with every term nonzero, so no term can
    /// drop out of (or multiply into) the eviction arithmetic.
    #[test]
    fn the_budget_sweep_total_is_the_exact_five_term_sum() {
        let dir = scratch_dir("budget-five-terms");
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let embedder = std::sync::Arc::new(crate::registry::test_support::MockEmbeddings::fruity(
            &calls,
        ));
        let state =
            crate::registry::test_support::boot_for_passage_embedding(&dir, embedder, 20_000);
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("青嶺酒造", "代表銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("第1章".to_string(), "杜氏は高瀬である。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        state
            .search_passages(
                &state.id_of("sake"),
                "杜氏",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("sake").unwrap();
        let inner = entry.inner.read();
        let Slot::Hot(context) = &inner.slot else {
            panic!("the writes above leave the slot hot");
        };
        let resident = context.footprint();
        drop(inner);
        let terms = [
            ("graph", resident),
            ("vectors", entry.vectors_footprint()),
            ("passages", entry.passages_footprint()),
            ("bm25", entry.bm25_footprint()),
            ("passage_vectors", entry.passage_vectors_footprint()),
        ];
        for (term, bytes) in terms {
            assert!(bytes > 1, "the {term} term must be nonzero for this pin");
        }
        let expected: usize = terms.iter().map(|&(_, bytes)| bytes).sum();

        // BUDGET_SWEEP_PERIOD consecutive calls cross the
        // reconciliation beat exactly once, whatever phase the op
        // counter is in — the sweep on that beat stores the measured
        // total, and the off-beat calls after it leave the stored
        // value alone.
        for _ in 0..BUDGET_SWEEP_PERIOD {
            state.enforce_budget("sake");
        }
        assert_eq!(
            state.0.resident_estimate.load(Ordering::Relaxed),
            expected as i64,
            "the reconciled estimate must be the exact five-term sum"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// Evicting a passage store with NOTHING pending must not compact:
    /// the snapshot on disk is already current, and a rewrite would
    /// spend an fsync (and churn the file) on every clean eviction.
    #[test]
    #[cfg(unix)]
    fn evicting_a_clean_passage_store_does_not_rewrite_its_snapshot() {
        use std::os::unix::fs::MetadataExt;

        let dir = scratch_dir("evict-clean-passages");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("第1章".to_string(), "杜氏は高瀬である。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();
        // First eviction compacts the pending log into the snapshot.
        assert!(state.evict_entry("sake", &entry));
        let snapshot = crate::registry::passages_path(&dir, &state.stem_of("sake").unwrap());
        let inode = fs::metadata(&snapshot).unwrap().ino();

        // Resident again with nothing pending …
        state
            .search_passages(
                &state.id_of("sake"),
                "杜氏",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        // … a second eviction must leave the snapshot file alone.
        assert!(state.evict_entry("sake", &entry));
        assert_eq!(
            fs::metadata(&snapshot).unwrap().ino(),
            inode,
            "a clean store's eviction rewrote its snapshot"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The documented defaults and small helpers, pinned by value: a
    /// silently drifted constant (a WAL cap in kilobytes, an epoch
    /// clock answering 1) corrupts behavior far from its definition.
    #[test]
    fn documented_defaults_and_helpers_hold_their_values() {
        assert_eq!(DEFAULT_WAL_MAX_BYTES, 256 * 1024 * 1024);
        assert_eq!(DEFAULT_PASSAGES_WAL_MAX_BYTES, 1024 * 1024 * 1024);
        assert_eq!(DEFAULT_CACHE_BYTES, 512 * 1024 * 1024);
        // TAGURU_CACHE_BYTES is a real deployment knob a developer's
        // shell (or CI) might already have set — scope it out for this
        // one assertion rather than assume it's absent, then restore
        // whatever was there.
        let cache_bytes_var = std::env::var("TAGURU_CACHE_BYTES").ok();
        unsafe { std::env::remove_var("TAGURU_CACHE_BYTES") };
        assert_eq!(BootConfig::from_env().cache_bytes, DEFAULT_CACHE_BYTES);
        if let Some(value) = cache_bytes_var {
            unsafe { std::env::set_var("TAGURU_CACHE_BYTES", value) };
        }
        assert_eq!(BUDGET_SWEEP_PERIOD, 64);
        assert_eq!(ContextStats::TOP_CONCEPTS, 10);
        assert_eq!(ContextStats::LABEL_SAMPLE, 50);
        assert_eq!(CueCache::CAP, 1024);
        assert!(
            unix_now() > 1_700_000_000,
            "the epoch clock must answer real seconds"
        );
        let stats = ContextStats {
            associations: 4,
            dead_edges: 1,
            ..ContextStats::default()
        };
        assert!(
            (stats.dead_ratio() - 0.25).abs() < 1e-9,
            "{}",
            stats.dead_ratio()
        );
        let clean = ContextStats {
            associations: 4,
            ..ContextStats::default()
        };
        assert_eq!(clean.dead_ratio(), 0.0);
    }

    /// Every cue-cache read advances the recency clock — a stalled
    /// clock stamps every refresh with the same tick and LRU decays
    /// into insertion order (with ties left to hash order).
    #[test]
    fn a_cue_cache_read_advances_the_recency_clock() {
        let mut cache = CueCache::default();
        cache.insert("a".to_string(), Arc::new(vec![1.0]));
        assert_eq!(cache.tick, 1);
        assert!(cache.get("a").is_some());
        assert_eq!(cache.tick, 2, "a read is a recency event");
        assert!(cache.get("missing").is_none());
        assert_eq!(cache.tick, 3, "even a miss advances the clock");
    }

    // Moved from retrieval_cache.rs (issue #605): that file neither
    // defines nor uses CueCache, `RetrievalCache`'s own separate LRU.

    #[test]
    fn cue_cache_get_promotes_recency_so_eviction_spares_the_touched_entry() {
        let mut cache = CueCache::default();
        for i in 0..CueCache::CAP {
            cache.insert(format!("cue{i}"), Arc::new(vec![i as f32]));
        }
        // Touching cue0 makes it the most recently used entry, even
        // though it was the first one inserted.
        assert!(cache.get("cue0").is_some());
        // The cache is at capacity, so this eviction must reach for the
        // least recently used entry — cue1, never touched again after
        // its insert — not the oldest insertion, which is cue0.
        cache.insert("fresh-cue".to_string(), Arc::new(vec![-1.0]));
        assert!(
            cache.get("cue0").is_some(),
            "a touched entry must survive the next eviction"
        );
        assert!(
            cache.get("cue1").is_none(),
            "the least recently used entry must be the one evicted"
        );
        assert!(cache.get("fresh-cue").is_some());
    }

    #[test]
    fn cue_cache_insert_does_not_overwrite_an_existing_key() {
        let mut cache = CueCache::default();
        cache.insert("cue".to_string(), Arc::new(vec![1.0]));
        cache.insert("cue".to_string(), Arc::new(vec![2.0]));
        assert_eq!(*cache.get("cue").unwrap(), vec![1.0]);
    }

    /// Issue #563 item 3: re-inserting an already-resident key must
    /// still count as a recency touch, or a cue that keeps getting
    /// resolved (its `get` at the top of `cue_vector` misses because
    /// it raced eviction, then `insert` re-adds it) reads as
    /// never-touched to the LRU and can be evicted while genuinely hot.
    #[test]
    fn cue_cache_reinsert_of_an_existing_key_counts_as_a_recency_touch() {
        let mut cache = CueCache::default();
        for i in 0..CueCache::CAP {
            cache.insert(format!("cue{i}"), Arc::new(vec![i as f32]));
        }
        // Re-inserting cue0 (its value already resident) must promote
        // it exactly like a `get` would, with no read in between.
        cache.insert("cue0".to_string(), Arc::new(vec![0.0]));
        cache.insert("fresh-cue".to_string(), Arc::new(vec![-1.0]));
        assert!(
            cache.get("cue0").is_some(),
            "a re-inserted entry must survive the next eviction"
        );
        assert!(
            cache.get("cue1").is_none(),
            "the least recently touched entry must be the one evicted"
        );
    }

    /// Issue #563 item 1's other half: a resident cue's width can
    /// drift out from under it if a backend swap changes the
    /// embedding dimension behind an unchanged model name. Every
    /// resident vector must agree on one width — a stale-width cue
    /// left in place would score a silent 0.0 against every table
    /// (`similarity`'s width-mismatch sentinel) forever, since nothing
    /// else in the cue cache ever re-checks it.
    #[test]
    fn cue_cache_insert_at_a_new_width_clears_stale_width_entries() {
        let mut cache = CueCache::default();
        cache.insert("old".to_string(), Arc::new(vec![1.0, 0.0, 0.0]));
        assert!(cache.get("old").is_some());

        // A backend swap answers a different width under the same
        // model name: the next insert must wipe the old-width entry
        // rather than let it sit unreachable-but-present.
        cache.insert("new".to_string(), Arc::new(vec![1.0, 0.0]));
        assert!(
            cache.get("old").is_none(),
            "a width change must clear every entry at the stale width"
        );
        assert_eq!(*cache.get("new").unwrap(), vec![1.0, 0.0]);

        // Further same-width inserts are unaffected.
        cache.insert("newer".to_string(), Arc::new(vec![0.0, 1.0]));
        assert!(cache.get("new").is_some());
        assert!(cache.get("newer").is_some());
    }

    /// Every operation stamps the LRU clock onto the entry — and the
    /// stamp is the clock's NEW value, so a fresh boot's first touch
    /// is 1, never the pre-increment 0 that reads as never-touched.
    #[test]
    fn every_operation_stamps_the_advanced_lru_clock() {
        let dir = scratch_dir("touch-clock");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();
        let clock_before = state.0.clock.load(Ordering::Relaxed);
        state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        let clock_after = state.0.clock.load(Ordering::Relaxed);
        assert_eq!(clock_after, clock_before + 1, "one operation, one tick");
        assert_eq!(
            entry.last_touch.load(Ordering::Relaxed),
            clock_after,
            "the stamp is the advanced value, not the pre-increment one"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// An in-place index update (a store landing on a resident,
    /// just-persisted index) must mark the sidecar dirty again — the
    /// disk copy no longer matches, and a clean flag would let the
    /// next eviction drop the update on the floor.
    #[test]
    fn an_in_place_bm25_update_re_dirties_the_sidecar() {
        let dir = scratch_dir("bm25-inplace-dirty");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "杜氏は高瀬である。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .search_passages(
                &state.id_of("sake"),
                "杜氏",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();
        state.flush_bm25("sake", &entry);
        assert!(
            !entry.bm25_dirty.load(Ordering::Relaxed),
            "the flush persisted the fresh index"
        );

        let mut update = BTreeMap::new();
        update.insert("doc-b".to_string(), "仕込み水は伏流水。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(update))
            .unwrap()
            .unwrap();
        assert!(
            entry.bm25_dirty.load(Ordering::Relaxed),
            "an in-place update must re-dirty the sidecar"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// `flush_bm25`'s `None` arm (`Dropped since (eviction): its own
    /// save path ran`) has no test — the only direct caller
    /// (`an_in_place_bm25_update_re_dirties_the_sidecar` above) always
    /// has a live index. Forces the documented race directly: dirty,
    /// but nothing in memory to serialize.
    #[test]
    fn flush_bm25_skips_a_dirty_flag_with_no_index_to_persist() {
        let dir = scratch_dir("flush-bm25-none-index");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();

        entry.bm25_dirty.store(true, Ordering::Relaxed);
        *entry.bm25.write() = None;

        state.flush_bm25("sake", &entry);

        assert!(
            !entry.bm25_dirty.load(Ordering::Relaxed),
            "the dirty flag is swapped off unconditionally before the None check"
        );
        assert!(
            !bm25_path(&dir, &state.stem_of("sake").unwrap()).exists(),
            "nothing must be written when there is no index to persist"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// `flush_bm25`'s tombstone fence (`read_unless_deleted`) has no
    /// test either — it exists to stop a stalled flusher from
    /// recreating a sidecar a racing delete just removed. Reached
    /// directly (no race needed): tombstone the entry, then call
    /// `flush_bm25` on the stale handle a caller like `flush_dirty`
    /// would still be holding.
    #[test]
    fn flush_bm25_refuses_to_recreate_a_sidecar_beside_a_tombstone() {
        let dir = scratch_dir("flush-bm25-tombstone");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "杜氏は高瀬である。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .search_passages(
                &state.id_of("sake"),
                "杜氏",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();
        state.flush_bm25("sake", &entry);
        assert!(bm25_path(&dir, &entry.id).exists());

        state.delete(&state.id_of("sake")).unwrap().unwrap();
        assert!(
            !bm25_path(&dir, &entry.id).exists(),
            "sanity: delete must have removed the sidecar already"
        );

        // The entry's own index is still live in memory (`delete` does
        // not touch it) — only the tombstone fence stands between this
        // call and recreating the file `delete` just removed.
        entry.bm25_dirty.store(true, Ordering::Relaxed);
        state.flush_bm25("sake", &entry);

        assert!(
            !bm25_path(&dir, &entry.id).exists(),
            "the fence must stop a stale handle from resurrecting a \
             deleted context's sidecar"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// `truncate_wal`'s `ship_progress` deferral (`engine.rs:254-258`)
    /// has no test anywhere in the registry-level suite —
    /// `BootOptions.ship_progress` is never set to `Some(..)` outside
    /// `src/ship/tests.rs` (which exercises `ShipProgress::allows_reset`
    /// directly, never through a live flush) and a few production
    /// wiring sites. A shipper that has shipped nothing yet must defer
    /// the housekeeping reset rather than open a gap in the shipped
    /// stream.
    #[test]
    fn truncate_wal_defers_the_reset_while_shipping_progress_lags() {
        let dir = scratch_dir("truncate-wal-ship-defer");
        let ship_progress = Arc::new(crate::ship::ShipProgress::new(0));
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                ship_progress: Some(Arc::clone(&ship_progress)),
                ..BootOptions::default()
            },
        )
        .unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // Two separate batches so `wal_seq` (and so the flush's
        // watermark, `wal_seq - 1`) is > 0 — at exactly 0 an empty
        // shipped-lane map already reads as "caught up" (`0 >= 0`) and
        // the deferral never engages.
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let wal = wal_path(&dir, &state.stem_of("sake").unwrap());
        let before = fs::metadata(&wal).unwrap().len();
        assert!(
            before > 0,
            "sanity: the log must hold both batches before the flush"
        );

        state.flush_dirty();

        let after = fs::metadata(&wal).unwrap().len();
        assert_eq!(
            after, before,
            "a shipper that has shipped nothing yet must defer the \
             reset, not truncate a log the shipped stream has not \
             caught up to"
        );

        let _ = fs::remove_dir_all(dir);
    }

    fn leave_a_reset_waiting_for_the_shipper(
        tag: &str,
    ) -> (PathBuf, AppState, Arc<crate::ship::ShipProgress>, String) {
        let dir = scratch_dir(tag);
        let (state, ship_progress) = boot_shipping_with_storage_ceiling(&dir, u64::MAX);
        let id = state.create("sake", ContextMeta::default()).unwrap();
        dirty_write(&state, &id, "高瀬");
        dirty_write(&state, &id, "佐藤");
        assert_eq!(state.flush_dirty(), ["sake"]);
        assert!(file_len(wal_path(&dir, &id)) > 0);
        (dir, state, ship_progress, id)
    }

    fn objects_after_a_restart(dir: &Path, state: AppState, id: &str) -> Vec<String> {
        drop(state);
        objects(
            &AppState::boot(dir.to_path_buf(), usize::MAX, None).unwrap(),
            id,
        )
    }

    #[test]
    fn a_reset_that_waited_for_the_shipper_runs_while_the_context_is_idle() {
        let (dir, state, ship_progress, id) =
            leave_a_reset_waiting_for_the_shipper("owed-reset-idle");
        let wal = wal_path(&dir, &id);
        let log = fs::read(&wal).unwrap();
        let image = fs::read(image_path(&dir, &id)).unwrap();
        let entry = state.lookup_id(&id).unwrap();

        ship_progress.note_shipped(&wal, state.incarnation_of(&id), 1);
        assert_eq!(state.flush_dirty(), Vec::<String>::new());
        assert_eq!(
            fs::read(&wal).unwrap(),
            log,
            "the bucket lacks the last record"
        );

        ship_progress.note_shipped(&wal, state.incarnation_of(&id), 2);
        assert_eq!(state.flush_dirty(), Vec::<String>::new());
        assert_eq!(file_len(wal), 0);
        assert_eq!(entry.inner.read().wal_bytes, 0);
        assert_eq!(fs::read(image_path(&dir, &id)).unwrap(), image);
        assert_eq!(objects_after_a_restart(&dir, state, &id), ["佐藤", "高瀬"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_save_keeps_the_log_of_a_context_created_again_after_the_deleted_one_shipped() {
        let (dir, state, ship_progress, id) =
            leave_a_reset_waiting_for_the_shipper("owed-reset-recreated");
        let wal = wal_path(&dir, &id);
        ship_progress.note_shipped(&wal, state.incarnation_of(&id), 2);
        state.delete(&id).unwrap().unwrap();
        let created = state.create_if_absent(&id, "sake", ContextMeta::default());
        assert!(created.unwrap());
        dirty_write(&state, &id, "鈴木");
        let log = fs::read(&wal).unwrap();

        assert_eq!(state.flush_dirty(), ["sake"]);

        assert_eq!(fs::read(&wal).unwrap(), log);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_reset_that_waited_for_the_shipper_runs_after_an_eviction_without_loading_the_graph() {
        let (dir, state, ship_progress, id) =
            leave_a_reset_waiting_for_the_shipper("owed-reset-evicted");
        let wal = wal_path(&dir, &id);
        let entry = state.lookup_id(&id).unwrap();
        assert!(state.evict_entry("sake", &entry));

        ship_progress.note_shipped(&wal, state.incarnation_of(&id), 2);
        state.flush_dirty();

        assert_eq!(file_len(wal), 0);
        assert!(matches!(entry.inner.read().slot, Slot::Cold));
        assert_eq!(objects_after_a_restart(&dir, state, &id), ["佐藤", "高瀬"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_owed_reset_keeps_a_record_that_is_only_in_the_log() {
        let (dir, state, ship_progress, id) =
            leave_a_reset_waiting_for_the_shipper("owed-reset-unsaved");
        let wal = wal_path(&dir, &id);
        let logged_but_not_applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            state.logged_write(
                &id,
                &[WalOp::Associate(assoc_op(
                    "青嶺酒造",
                    "杜氏",
                    "鈴木",
                    1.0,
                    None,
                ))],
                |_| -> usize { panic!("the write stops between its log record and the graph") },
                |applied| *applied,
            )
        }));
        assert!(logged_but_not_applied.is_err());
        let log = fs::read(&wal).unwrap();

        ship_progress.note_shipped(&wal, state.incarnation_of(&id), u64::MAX);
        state.flush_dirty();

        assert_eq!(fs::read(&wal).unwrap(), log);
        assert_eq!(
            objects_after_a_restart(&dir, state, &id),
            ["佐藤", "鈴木", "高瀬"]
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_reset_that_waited_for_the_shipper_still_runs_after_the_graph_was_loaded_again() {
        let (dir, state, ship_progress, id) =
            leave_a_reset_waiting_for_the_shipper("owed-reset-reloaded");
        let wal = wal_path(&dir, &id);
        assert!(state.evict_entry("sake", &state.lookup_id(&id).unwrap()));
        assert_eq!(objects(&state, &id), ["佐藤", "高瀬"]);

        ship_progress.note_shipped(&wal, state.incarnation_of(&id), 2);
        state.flush_dirty();

        assert_eq!(file_len(wal), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_log_written_after_the_graph_was_loaded_again_waits_until_that_write_has_shipped() {
        let (dir, state, ship_progress, id) =
            leave_a_reset_waiting_for_the_shipper("owed-reset-written-after-reload");
        let wal = wal_path(&dir, &id);
        assert!(state.evict_entry("sake", &state.lookup_id(&id).unwrap()));
        assert_eq!(objects(&state, &id), ["佐藤", "高瀬"]);
        dirty_write(&state, &id, "鈴木");
        let log = fs::read(&wal).unwrap();

        ship_progress.note_shipped(&wal, state.incarnation_of(&id), 2);
        assert_eq!(state.flush_dirty(), ["sake"]);
        assert_eq!(fs::read(&wal).unwrap(), log);

        ship_progress.note_shipped(&wal, state.incarnation_of(&id), 3);
        state.flush_dirty();
        assert_eq!(file_len(wal), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_owed_reset_keeps_the_records_missing_from_an_image_restored_from_a_backup() {
        for loaded_before_the_flush in [true, false] {
            let (dir, state, ship_progress, id) =
                leave_a_reset_waiting_for_the_shipper("owed-reset-restored");
            let wal = wal_path(&dir, &id);
            let older_image = fs::read(image_path(&dir, &id)).unwrap();
            dirty_write(&state, &id, "鈴木");
            assert_eq!(state.flush_dirty(), ["sake"]);
            assert!(state.evict_entry("sake", &state.lookup_id(&id).unwrap()));
            fs::write(image_path(&dir, &id), older_image).unwrap();
            if loaded_before_the_flush {
                assert_eq!(objects(&state, &id), ["佐藤", "鈴木", "高瀬"]);
            }

            ship_progress.note_shipped(&wal, state.incarnation_of(&id), u64::MAX);
            state.flush_dirty();

            assert_eq!(
                objects_after_a_restart(&dir, state, &id),
                ["佐藤", "鈴木", "高瀬"]
            );
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn an_owed_reset_waits_until_a_graph_that_failed_to_load_can_be_read_again() {
        let (dir, state, ship_progress, id) =
            leave_a_reset_waiting_for_the_shipper("owed-reset-unreadable");
        let wal = wal_path(&dir, &id);
        let image = image_path(&dir, &id);
        let hidden = image.with_extension("hidden");
        let entry = state.lookup_id(&id).unwrap();
        assert!(state.evict_entry("sake", &entry));
        fs::rename(&image, &hidden).unwrap();
        assert!(state.read_context(&id, |_| ()).is_err());
        fs::rename(&hidden, &image).unwrap();

        ship_progress.note_shipped(&wal, state.incarnation_of(&id), 2);
        state.flush_dirty();
        assert!(file_len(wal.clone()) > 0);

        entry.inner.write().load_failure.as_mut().unwrap().0 -= LOAD_FAILURE_RETRY;
        assert_eq!(objects(&state, &id), ["佐藤", "高瀬"]);
        state.flush_dirty();
        assert_eq!(file_len(wal), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_owed_reset_keeps_an_acknowledged_record_whose_append_reported_a_failure() {
        let (dir, state, ship_progress, id) =
            leave_a_reset_waiting_for_the_shipper("owed-reset-leaked");
        let wal = wal_path(&dir, &id);
        let associate = |object| WalOp::Associate(assoc_op("青嶺酒造", "杜氏", object, 1.0, None));
        let batch = [associate("鈴木"), associate("田中")];
        let image = fs::read(image_path(&dir, &id)).unwrap();
        block_image(&dir, &id);
        wal::fail_appends_after(1);
        let acknowledged = state.logged_write(
            &id,
            &batch,
            |context| apply_op(context, &batch[0]).map(|_| 1).unwrap(),
            |applied| *applied,
        );
        assert!(matches!(acknowledged, Ok(1)));
        wal::append_batch(&wal, 3, &batch[..1]).unwrap();

        ship_progress.note_shipped(&wal, state.incarnation_of(&id), u64::MAX);
        state.flush_dirty();

        unblock_image(&dir, &id);
        fs::write(image_path(&dir, &id), image).unwrap();
        assert_eq!(
            objects_after_a_restart(&dir, state, &id),
            ["佐藤", "鈴木", "高瀬"]
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_owed_reset_of_a_deleted_context_leaves_its_successors_log_alone() {
        let (dir, state, ship_progress, id) =
            leave_a_reset_waiting_for_the_shipper("owed-reset-deleted");
        let wal = wal_path(&dir, &id);
        let deleted = state.lookup_id(&id).unwrap();
        state.delete(&id).unwrap().unwrap();
        state
            .create_if_absent(&id, "sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        dirty_write(&state, &id, "鈴木");
        let log = fs::read(&wal).unwrap();

        ship_progress.note_shipped(&wal, state.incarnation_of(&id), u64::MAX);
        state.settle_owed_log_reset("sake", &deleted);

        assert_eq!(fs::read(&wal).unwrap(), log);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_reset_is_tried_again_while_the_context_is_idle() {
        let (dir, state, ship_progress, id) =
            leave_a_reset_waiting_for_the_shipper("owed-reset-failed");
        let wal = wal_path(&dir, &id);
        ship_progress.note_shipped(&wal, state.incarnation_of(&id), 2);

        crate::storage::fail_persistence_ops_after(0);
        state.flush_dirty();
        assert!(!crate::storage::clear_persistence_fault());
        assert!(file_len(wal.clone()) > 0);

        state.flush_dirty();
        assert_eq!(file_len(wal), 0);
        let _ = fs::remove_dir_all(dir);
    }

    /// count_source_edges answers the REAL per-source count — the
    /// number retract previews and quota decisions ride on.
    #[test]
    fn count_source_edges_counts_the_real_edges() {
        let dir = scratch_dir("count-source-edges");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![
                    assoc_op("a", "l1", "b", 1.0, Some("s1")),
                    assoc_op("c", "l2", "d", 1.0, Some("s1")),
                    assoc_op("e", "l3", "f", 1.0, Some("s2")),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            state
                .count_source_edges(&state.id_of("sake"), "s1")
                .unwrap(),
            2
        );
        assert_eq!(
            state
                .count_source_edges(&state.id_of("sake"), "s2")
                .unwrap(),
            1
        );
        assert_eq!(
            state
                .count_source_edges(&state.id_of("sake"), "absent")
                .unwrap(),
            0
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// A compaction bumps the image generation by exactly one — the
    /// fence a staged-but-unpublished flush uses to notice the slot it
    /// captured was rewritten under it.
    #[test]
    fn compaction_bumps_the_image_generation() {
        let dir = scratch_dir("compact-generation");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("s1"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();
        let generation = entry.inner.read().image_generation;
        state
            .compact_context(&state.id_of("sake"), Deadline::unbounded())
            .unwrap();
        assert_eq!(
            entry.inner.read().image_generation,
            generation + 1,
            "one compaction, one generation"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cache_use_charges_the_budget_only_for_the_lanes_it_made_resident() {
        use crate::registry::test_support::{MockEmbeddings, boot_for_passage_embedding};

        let dir = scratch_dir("cache-gain-lanes");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let id = state.id_of("fruit");
        state
            .store_passages(
                &id,
                plain(BTreeMap::from([(
                    "doc-a".to_string(),
                    "りんごは真っ赤に実った。\n\nりんごの収穫は秋。".to_string(),
                )])),
            )
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&id, Deadline::unbounded())
            .unwrap()
            .unwrap();
        let entry = state.lookup_named("fruit").unwrap();
        assert!(state.evict_entry("fruit", &entry));
        let cold = entry.cache_residency();
        assert_eq!(entry.cache_bytes_gained_since(&cold), None);

        state
            .search_passages(&id, "りんご", 3, None, None, Deadline::unbounded())
            .unwrap()
            .unwrap();
        let passages = entry.passages_footprint();
        let bm25 = entry.bm25_footprint();
        let vectors = entry.passage_vectors_footprint();
        assert!(passages > 0 && bm25 > 0 && vectors > 0);
        assert!(passages != bm25 && bm25 != vectors && passages != vectors);

        assert_eq!(
            entry.cache_bytes_gained_since(&cold),
            Some(passages + bm25 + vectors)
        );
        assert_eq!(
            entry.cache_bytes_gained_since(&entry.cache_residency()),
            Some(0)
        );
        let gained_since = |passage_bytes, bm25_resident, passage_vectors_resident| {
            let passage_store = entry.passages.lock().as_ref().map(Arc::downgrade);
            entry.cache_bytes_gained_since(&CacheResidency {
                passage_store,
                passage_bytes,
                bm25_resident,
                passage_vectors_resident,
            })
        };
        assert_eq!(gained_since(passages, false, true), Some(bm25));
        assert_eq!(gained_since(passages, true, false), Some(vectors));
        assert_eq!(gained_since(passages - 1, true, true), Some(1));
        assert_eq!(gained_since(passages + 1, true, true), Some(0));

        let warm = entry.cache_residency();
        assert!(state.evict_entry("fruit", &entry));
        state
            .search_passages(&id, "りんご", 3, None, None, Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            entry.cache_bytes_gained_since(&warm),
            Some(passages + bm25 + vectors),
            "a store evicted and loaded again since the snapshot is charged in full"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pinned_contexts_passage_use_is_not_charged_to_the_budget() {
        let dir = scratch_dir("cache-gain-pinned");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        for name in ["pinned", "plain"] {
            state
                .create(name, ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .store_passages(
                    &state.id_of(name),
                    plain(BTreeMap::from([("doc".to_string(), "本文。".to_string())])),
                )
                .unwrap()
                .unwrap();
            let entry = state.lookup_named(name).unwrap();
            assert!(state.evict_entry(name, &entry));
        }
        state
            .update_meta(&state.id_of("pinned"), None, Some(true), None, None)
            .unwrap()
            .unwrap();
        state.enforce_budget("");
        let charged = || state.0.resident_estimate.load(Ordering::Relaxed);
        let before = charged();

        state
            .lookup_passages(&state.id_of("pinned"), &["doc".to_string()])
            .unwrap()
            .unwrap();
        assert_eq!(charged(), before, "a pinned context is outside the budget");

        state
            .lookup_passages(&state.id_of("plain"), &["doc".to_string()])
            .unwrap()
            .unwrap();
        let plain_entry = state.lookup_named("plain").unwrap();
        assert_eq!(
            charged(),
            before + plain_entry.passages_footprint() as i64,
            "an unpinned one is charged what it loaded"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_passage_lookup_does_not_wait_for_the_search_index_or_the_paragraph_vectors() {
        let dir = scratch_dir("cache-probe-nonblocking");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let id = state.id_of("sake");
        state
            .store_passages(
                &id,
                plain(BTreeMap::from([("doc".to_string(), "本文。".to_string())])),
            )
            .unwrap()
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();

        let index_being_built = entry.bm25.write();
        let vectors_being_loaded = entry.passage_vectors.lock();
        let (answered, answer) = std::sync::mpsc::channel();
        let in_time = std::thread::scope(|scope| {
            scope.spawn(|| {
                let found = state.lookup_passages(&id, &["doc".to_string()]);
                answered.send(found.unwrap().unwrap().0.len()).unwrap();
            });
            let in_time = answer.recv_timeout(std::time::Duration::from_secs(30));
            drop(index_being_built);
            drop(vectors_being_loaded);
            in_time
        });
        assert_eq!(in_time, Ok(1));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_use_whose_passage_store_cannot_load_does_not_mark_the_context_as_used() {
        let dir = scratch_dir("cache-use-load-failure");
        let log = {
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
            crate::registry::passages_wal_path(&dir, &state.stem_of("sake").unwrap())
        };
        let mut corrupt = fs::read(&log).unwrap();
        corrupt.splice(0..0, *b"not json\n");
        fs::write(&log, &corrupt).unwrap();

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let entry = state.lookup_named("sake").unwrap();
        let stamp = entry.last_touch.load(Ordering::Relaxed);
        assert!(
            state
                .lookup_passages(&state.id_of("sake"), &["doc".to_string()])
                .unwrap()
                .is_err()
        );
        assert_eq!(entry.last_touch.load(Ordering::Relaxed), stamp);

        let _ = fs::remove_dir_all(dir);
    }
}
