use super::*;

impl AppState {
    /// The shared observability registry — the HTTP middleware records
    /// into it, GET /metrics renders it.
    pub fn metrics(&self) -> &Metrics {
        &self.0.metrics
    }

    /// Attempts to become the sole maintenance sweep; `None` means one is
    /// already running. The returned guard is what keeps the server
    /// closed to ordinary traffic — dropping it (by any means) reopens.
    pub fn try_enter_maintenance(&self) -> Option<MaintenanceGuard> {
        self.0
            .metrics
            .try_enter_maintenance()
            .then(|| MaintenanceGuard(self.clone()))
    }

    /// Counts one successful retrieval twice over: the aggregate
    /// searches family (by operation) and the `context`'s own usage row.
    pub fn note_search(&self, op: crate::metrics::SearchOp, id: &str, empty: bool) {
        self.0.metrics.record_search(op, empty);
        self.note_read(id, empty);
    }

    /// Bumps a `context`'s read counters — relaxed atomics only, so a
    /// read is counted without ever waiting on the entry lock. Unknown
    /// ids (a delete racing the response) are silently skipped.
    pub fn note_read(&self, id: &str, empty: bool) {
        let Some(entry) = self.lookup_id(id) else {
            return;
        };
        entry.usage.reads.fetch_add(1, Ordering::Relaxed);
        if empty {
            entry.usage.empty_reads.fetch_add(1, Ordering::Relaxed);
        }
        entry
            .usage
            .last_read_epoch
            .store(unix_now(), Ordering::Relaxed);
        entry.usage_dirty.store(true, Ordering::Relaxed);
    }

    /// Counts one schema pre-write check: the aggregate
    /// `taguru_schema_checks_total{outcome}` family, plus — only when
    /// it found something — the `context`'s own `schema_violations` row
    /// (#388, S10 of #218's ADR 0009 split §15). `violations` is
    /// `check.violations.len()`, never `check.reserved`'s count: a
    /// reserved-label conflict is a namespace collision, not a schema
    /// violation. Call sites are exactly the two write entrances a
    /// schema gates — `POST /contexts/{id}/associations` and
    /// `predicted_schema_rejection`'s `Apply` purpose — never a
    /// dry-run or the audit/validate diagnostics, so `outcome` here
    /// can never disagree with what actually happened to the write.
    /// Unknown names (a delete racing the response) drop the
    /// per-`context` half silently, same as `note_read`.
    ///
    /// No `violations > 0` guard: at `violations == 0` the fetch-add
    /// below is a no-op regardless of whether it runs (`fetch_add(0,
    /// ..)`), so a guard here would be redundant, not just untested —
    /// same reasoning `engine.rs`'s `logged_write` applies to its own
    /// `landed > 0` re-append guard.
    pub(crate) fn note_schema_check(
        &self,
        id: &str,
        outcome: crate::metrics::SchemaOutcome,
        violations: usize,
    ) {
        self.0.metrics.record_schema_check(outcome);
        if let Some(entry) = self.lookup_id(id) {
            entry
                .schema_violations
                .fetch_add(violations as u64, Ordering::Relaxed);
        }
    }

    /// Bumps a `context`'s write counter, same contract as
    /// [`AppState::note_read`].
    pub fn note_write(&self, id: &str) {
        let Some(entry) = self.lookup_id(id) else {
            return;
        };
        entry.usage.writes.fetch_add(1, Ordering::Relaxed);
        entry
            .usage
            .last_write_epoch
            .store(unix_now(), Ordering::Relaxed);
        entry.usage_dirty.store(true, Ordering::Relaxed);
    }

    /// Persists every usage snapshot the sidecars have not seen — the
    /// graceful-shutdown sweep behind the crash-loss contract on
    /// [`ContextUsage`]. Purely-read `contexts` never flush, so without
    /// this their counters would evaporate on every restart. Runs
    /// after the final [`AppState::flush_dirty`], so the stats written
    /// beside the counters are current.
    pub fn persist_usage(&self) {
        // A replica's usage counters are its own ephemeral view (its
        // reads, over sidecar seeds the writer shipped); persisting
        // them would diverge the cache for the next diff to claw back.
        if self.is_replica() {
            return;
        }
        for entry in self.snapshot() {
            if !entry.usage_dirty.swap(false, Ordering::Relaxed) {
                continue;
            }
            let Some(guard) = entry.lock_unless_deleted() else {
                continue;
            };
            let name = guard.name.clone();
            let outcome = write_meta(
                &self.0.data_dir,
                &entry.id,
                &guard.name,
                &guard.meta,
                &guard.stats,
                &entry.usage.snapshot(),
                entry.sidecar_revision(&guard, self.0.wal_enabled),
                guard.schema_digest.as_deref(),
            );
            if let Err(error) = outcome {
                entry.usage_dirty.store(true, Ordering::Relaxed);
                tracing::warn!("usage counters for '{name}' not persisted: {error}");
            }
        }
    }

    /// Re-stats every `context`'s non-WAL files into its entry's disk
    /// cache — the sweep behind the per-`context` gauges (issue #137)
    /// and the storage quotas, run from boot, the flusher's tick, and
    /// `POST /flush` (all via [`AppState::flush_dirty`]) — never from
    /// a scrape, which must not walk the data directory. The WAL lanes
    /// are absent on purpose: their live bookkeeping
    /// ([`EntryInner::wal_bytes`], `passages_wal_bytes`) already serves
    /// the scrape, so the per-`context` `wal` series sum exactly to the
    /// global gauges.
    ///
    /// Lag is the contract, not a bug, for the sidecars: a size lands
    /// on the scrape up to one flush interval after it lands on disk,
    /// the trade that buys zero scrape-time filesystem work.
    pub fn refresh_disk_usage(&self) {
        for entry in self.snapshot() {
            // Logs name the context; files are addressed by id.
            let name = entry.inner.read().name.clone();
            self.refresh_entry_disk_usage(&name, &entry);
        }
    }

    /// One entry's half of [`Self::refresh_disk_usage`]. Free unless
    /// something reads the numbers: the per-`context` gauges, or this
    /// `context`'s own declared storage ceiling.
    ///
    /// `false` when the image's size could not be read, so the recorded
    /// one may be stale.
    pub(super) fn refresh_entry_disk_usage(&self, name: &str, entry: &Entry) -> bool {
        let quota_needs_disk = self
            .0
            .context_quotas
            .get(entry.id.as_str())
            .is_some_and(|quota| quota.storage_bytes.is_some());
        if self.0.per_context_metrics == PerContextMetrics::Off && !quota_needs_disk {
            return true;
        }
        let dir = &self.0.data_dir;
        let stem = entry.id.as_str();
        // Held across the stats: of two concurrent refreshes, the one
        // that stats last must also be the one that stores last.
        let mut disk = entry.disk.lock();
        // `NotFound` is normal (the lane's file has never been
        // written, e.g. a context with no schema) and reads as
        // zero; any other error — a permission problem, EIO, a
        // rename racing the stat — reads as `None` so that lane
        // keeps its last-known size below rather than silently
        // becoming zero, which would understate a storage quota's
        // `used` and let growth through it should have refused
        // (issue #562 item 4).
        let len = |path: PathBuf| match fs::metadata(&path) {
            Ok(meta) => Some(meta.len()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Some(0),
            Err(error) => {
                tracing::warn!(
                    context = %name,
                    path = %path.display(),
                    %error,
                    "disk-usage stat failed; keeping the last known size"
                );
                self.0.metrics.record_disk_stat_failure();
                None
            }
        };
        let image = len(image_path(dir, stem));
        let passages = len(passages_path(dir, stem));
        // Meta + sources + gloss vectors + passage vectors +
        // BM25 + schema (ADR 0009 §5.1's optional per-context
        // document, `schema.rs`'s `write_atomic` target) —
        // every sidecar `context_files` names, image and
        // passages aside (their own lanes above).
        let sidecars = [
            meta_path(dir, stem),
            sources_path(dir, stem),
            vectors_path(dir, stem),
            pvectors_path(dir, stem),
            bm25_path(dir, stem),
            schema_path(dir, stem),
        ]
        .into_iter()
        .map(len)
        .sum::<Option<u64>>();
        // No tombstone check: stats only read, and a racing delete
        // just leaves a snapshot nobody will render — the entry is
        // already out of the registry the next scrape reads.
        *disk = ContextDiskUsage {
            image_bytes: image.unwrap_or(disk.image_bytes),
            passages_bytes: passages.unwrap_or(disk.passages_bytes),
            sidecar_bytes: sidecars.unwrap_or(disk.sidecar_bytes),
        };
        image.is_some()
    }

    /// Point-in-time gauges for a scrape, computed from the registry
    /// so they cannot drift: how many `contexts` exist, how many are
    /// resident, and the resident-bytes estimate — the actual measured
    /// footprint of every loaded graph plus its four cached stores
    /// (vectors, passages, BM25, passage vectors), pinned `contexts`
    /// included. This deliberately does NOT match `enforce_budget`'s
    /// own accounting (issue #562 item 5): the budget sweep skips
    /// pinned `contexts` entirely (`engine.rs`) and `recount_entry`
    /// counts a pinned entry's contribution as zero
    /// (`AppState::recount_entry`) — pinned residency is exactly the
    /// gap between this gauge and `resident_estimate`/the budget's
    /// notion of "what counts against the ceiling". A pinned-heavy
    /// fleet can show a large `taguru_resident_bytes` while the budget
    /// sees near-zero pressure; cross-referencing the per-`context`
    /// `taguru_context_resident_bytes` against `taguru_context_pinned`
    /// is what separates the two if that gap needs explaining.
    pub fn gauge_snapshot(&self) -> GaugeSnapshot {
        let snapshot = self.snapshot();
        let contexts_registered = snapshot.len() as u64;
        let mut contexts_resident = 0u64;
        let mut resident_bytes = 0u64;
        let mut wal_bytes = 0u64;
        let mut passages_wal_bytes = 0u64;
        let mut dead_edges_total = 0u64;
        let mut dead_attributions_total = 0u64;
        let mut arena_slack_total = 0u64;
        let mut unsourced_edges_total = 0u64;
        let mut unsourced_weight_total = 0.0f64;
        // Per-context rows ride the same single pass as the fleet-wide
        // sums, from the same per-entry reads — the two can never
        // disagree about one scrape's instant.
        let collect_rows = self.0.per_context_metrics != PerContextMetrics::Off;
        let mut per_context = Vec::new();
        for entry in snapshot {
            let inner = entry.inner.read();
            let name = inner.name.clone();
            let mut graph_footprint = 0u64;
            // (concepts, associations, labels, sources) — live for hot,
            // the last-saved stats snapshot for cold, exactly the
            // semantics `GET /contexts` serves.
            let counts;
            if let Slot::Hot(context) = &inner.slot {
                contexts_resident += 1;
                graph_footprint = context.footprint() as u64;
                dead_edges_total += context.dead_edges() as u64;
                dead_attributions_total += context.dead_attributions() as u64;
                arena_slack_total += context.arena_slack() as u64;
                let (unsourced_edges, unsourced_weight) = context.unsourced_summary();
                unsourced_edges_total += unsourced_edges as u64;
                unsourced_weight_total += unsourced_weight;
                counts = (
                    context.concept_count() as u64,
                    context.association_count() as u64,
                    context.label_count() as u64,
                    context.source_count() as u64,
                );
            } else {
                // Cold (or mid-delete): the graph is not in memory, so
                // this stays whatever `inner.stats` last cached at
                // eviction/compact/flush — the same staleness trade
                // `resident_bytes`'s hot-only branch already accepts,
                // just from the other side (dead weight persists on
                // disk whether or not the context is loaded).
                dead_edges_total += inner.stats.dead_edges as u64;
                dead_attributions_total += inner.stats.dead_attributions as u64;
                arena_slack_total += inner.stats.arena_slack as u64;
                unsourced_edges_total += inner.stats.unsourced_edges as u64;
                unsourced_weight_total += inner.stats.unsourced_weight;
                counts = (
                    inner.stats.concepts as u64,
                    inner.stats.associations as u64,
                    inner.stats.labels as u64,
                    inner.stats.sources as u64,
                );
            }
            resident_bytes += graph_footprint;
            let entry_wal_bytes = inner.wal_bytes;
            wal_bytes += entry_wal_bytes;
            let cold_passages_wal_bytes = inner.passages_wal_bytes;
            let pinned = inner.meta.pinned;
            drop(inner);
            let cache_footprint = entry.cache_footprint() as u64;
            resident_bytes += cache_footprint;
            // A resident store knows its own sizes; a cold one uses
            // the values `evict_entry` cached on the way down — the
            // gauge must not go blind just because a context was
            // evicted, nor re-`stat` the files on every scrape.
            let passages_disk = entry.passages_disk_bytes(cold_passages_wal_bytes);
            passages_wal_bytes += passages_disk.log;
            if collect_rows {
                let disk = *entry.disk.lock();
                // Declared ceilings ride the row (issue #136) so
                // usage-vs-quota is one division against the sibling
                // series, under the same knob and Top-N cut.
                let quota = self.0.context_quotas.get(entry.id.as_str());
                per_context.push(ContextGaugeRow {
                    name,
                    id: entry.id.clone(),
                    pinned,
                    resident_bytes: graph_footprint + cache_footprint,
                    disk_image_bytes: disk.image_bytes,
                    disk_wal_bytes: entry_wal_bytes,
                    disk_passages_bytes: passages_disk.snapshot,
                    disk_passages_wal_bytes: passages_disk.log,
                    disk_sidecar_bytes: disk.sidecar_bytes,
                    quota_storage_bytes: quota.and_then(|quota| quota.storage_bytes),
                    quota_cache_bytes: quota.and_then(|quota| quota.cache_bytes),
                    concepts: counts.0,
                    associations: counts.1,
                    labels: counts.2,
                    sources: counts.3,
                    schema_violations: entry.schema_violations.load(Ordering::Relaxed),
                });
            }
        }
        if let PerContextMetrics::Top(keep) = self.0.per_context_metrics {
            // Rank by total disk bytes (ties by name, then id — names
            // are not unique — so equal sizes cannot flap), cut, then
            // restore name order — the render stays deterministic and
            // diff-friendly either mode.
            per_context.sort_by(|a, b| {
                b.disk_total_bytes()
                    .cmp(&a.disk_total_bytes())
                    .then_with(|| a.name.cmp(&b.name))
                    .then_with(|| a.id.cmp(&b.id))
            });
            per_context.truncate(keep);
            per_context.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        }
        let (retrieval_cache_entries, retrieval_cache_bytes) = self.retrieval_cache_gauges();
        let semantic_cache_entries = self.semantic_cache_entries();
        let embed_slot_waiters = self.embed_slot_waiters();
        GaugeSnapshot {
            contexts_registered,
            groups_registered: self.0.groups.read().len() as u64,
            contexts_resident,
            resident_bytes,
            wal_bytes,
            passages_wal_bytes,
            dead_edges_total,
            dead_attributions_total,
            arena_slack_total,
            unsourced_edges_total,
            unsourced_weight_total,
            embed_breaker: self
                .0
                .embed_breaker
                .as_ref()
                .map(crate::embedding::EmbedBreaker::snapshot),
            rerank_breaker: self
                .0
                .rerank_breaker
                .as_ref()
                .map(crate::breaker::ProviderBreaker::snapshot),
            retrieval_cache_entries,
            retrieval_cache_bytes,
            semantic_cache_entries,
            embed_slot_waiters,
            per_context,
        }
    }

    pub fn context_count(&self) -> usize {
        self.0.registry.read().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::test_support::{
        assoc_op, plain, rendered, scratch_dir, stem_on_disk, test_id,
    };

    #[test]
    fn usage_notes_accumulate_and_survive_a_reboot_via_the_shutdown_sweep() {
        let dir = scratch_dir("usage-sweep");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state.note_read(&state.id_of("sake"), false);
            state.note_read(&state.id_of("sake"), true);
            state.note_write(&state.id_of("sake"));
            let usage = state.directory_entry("sake").unwrap().usage;
            assert_eq!((usage.reads, usage.empty_reads, usage.writes), (2, 1, 1));
            assert!(usage.last_read_epoch > 0);
            assert!(usage.last_write_epoch > 0);
            // Nothing marked the graph dirty since create, so no flush
            // will run: the sweep alone must put the counters on disk.
            state.persist_usage();
        }

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let usage = state.directory_entry("sake").unwrap().usage;
        assert_eq!((usage.reads, usage.empty_reads, usage.writes), (2, 1, 1));
        let _ = fs::remove_dir_all(&dir);
    }

    /// [`AppState::try_enter_maintenance`] is a one-shot CAS: a second
    /// call fails while the guard lives, and dropping it (the only way
    /// to release — success, a deadline, or a panic unwind all reach the
    /// same `Drop`) reopens the server for the next sweep.
    #[test]
    fn maintenance_guard_is_a_one_shot_cas_released_by_drop() {
        let dir = scratch_dir("maint-guard");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

        let guard = state.try_enter_maintenance().expect("first entry succeeds");
        assert!(state.metrics().maintenance_active());
        assert!(
            state.try_enter_maintenance().is_none(),
            "a second sweep must not overlap the first"
        );

        drop(guard);
        assert!(!state.metrics().maintenance_active());
        let _second = state
            .try_enter_maintenance()
            .expect("reopened once the guard drops");

        let _ = fs::remove_dir_all(dir);
    }

    /// `violations == 0` (the ordinary "OK" write) must bump only the
    /// aggregate `taguru_schema_checks_total` family — the per-`context`
    /// `schema_violations` row stays untouched, since it exists to
    /// track failures, not every check.
    #[test]
    fn note_schema_check_with_no_violations_only_bumps_the_aggregate() {
        let dir = scratch_dir("schema-check-no-violations");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        state.note_schema_check(
            &state.id_of("sake"),
            crate::metrics::SchemaOutcome::Warned,
            0,
        );

        let entry = state.lookup_named("sake").unwrap();
        assert_eq!(
            entry.schema_violations.load(Ordering::Relaxed),
            0,
            "the violations>0 gate must skip the per-context row entirely"
        );
        let text = rendered(&state);
        assert!(text.contains("taguru_schema_checks_total{outcome=\"warned\"} 1"));

        let _ = fs::remove_dir_all(dir);
    }

    /// A delete racing the response leaves `name` unknown to `lookup` —
    /// the same silent-skip contract `note_read`/`note_write` have. The
    /// aggregate counter (recorded first, unconditionally) must still
    /// land even though the per-`context` half has nothing to update.
    #[test]
    fn note_schema_check_on_an_unknown_context_still_bumps_the_aggregate() {
        let dir = scratch_dir("schema-check-unknown-context");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

        state.note_schema_check(
            &state.id_of("ghost"),
            crate::metrics::SchemaOutcome::Refused,
            3,
        );

        assert!(
            state.lookup_named("ghost").is_none(),
            "sanity: the context must not exist"
        );
        let text = rendered(&state);
        assert!(text.contains("taguru_schema_checks_total{outcome=\"refused\"} 1"));

        let _ = fs::remove_dir_all(dir);
    }

    /// A replica's usage counters are its own ephemeral view (issue
    /// #564): `persist_usage` must return before touching the sidecar
    /// or clearing `usage_dirty`, so a diff from the writer is never
    /// clobbered by locally-accumulated read/write counts.
    #[test]
    fn persist_usage_on_a_replica_leaves_sidecar_and_dirty_flag_untouched() {
        let dir = scratch_dir("persist-usage-replica");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state.note_write(&state.id_of("sake"));
            state.persist_usage();
        }
        let before = fs::read(meta_path(&dir, &stem_on_disk(&dir, "sake"))).unwrap();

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
        assert!(state.is_replica(), "sanity: the reopened boot is a replica");

        state.note_write(&state.id_of("sake"));
        let entry = state.lookup_named("sake").unwrap();
        assert!(
            entry.usage_dirty.load(Ordering::Relaxed),
            "note_write still marks dirty on a replica — only the sweep refuses"
        );

        state.persist_usage();

        assert!(
            entry.usage_dirty.load(Ordering::Relaxed),
            "persist_usage must return before clearing usage_dirty on a replica"
        );
        let after = fs::read(meta_path(&dir, &state.stem_of("sake").unwrap())).unwrap();
        assert_eq!(
            before, after,
            "a replica must never persist its own usage counters to the sidecar"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The write-failure re-mark (`gauges.rs:117-120`) exists so a
    /// failed persist is retried by the next sweep instead of silently
    /// losing the counters. Prove both halves: the failed attempt puts
    /// `usage_dirty` back to `true`, and a later, unfaulted sweep
    /// actually heals it.
    #[test]
    fn persist_usage_write_failure_re_marks_dirty_and_a_later_sweep_heals_it() {
        let dir = scratch_dir("persist-usage-write-fail");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state.note_write(&state.id_of("sake"));
        let entry = state.lookup_named("sake").unwrap();
        assert!(entry.usage_dirty.load(Ordering::Relaxed));

        fail_persistence_ops_after(0);
        state.persist_usage();
        assert!(
            !clear_persistence_fault(),
            "sanity: the injected failure must actually have fired"
        );
        assert!(
            entry.usage_dirty.load(Ordering::Relaxed),
            "a failed persist must re-mark the entry dirty so the next sweep retries it"
        );

        state.persist_usage();
        assert!(
            !entry.usage_dirty.load(Ordering::Relaxed),
            "the retried, unfaulted sweep must clear the dirty flag once it succeeds"
        );
        let usage = state.directory_entry("sake").unwrap().usage;
        assert_eq!(usage.writes, 1);

        let _ = fs::remove_dir_all(dir);
    }

    /// `refresh_disk_usage`'s early return (`gauges.rs:147-149`) fires
    /// only when NEITHER a per-`context` metrics collection NOR a
    /// declared storage quota needs the numbers — with per-`context`
    /// metrics off and no quota, the sweep must not touch the disk at
    /// all, leaving the entry's cached usage at its zero default.
    #[test]
    fn refresh_disk_usage_skips_the_sweep_when_nothing_needs_disk_numbers() {
        let dir = scratch_dir("quotas-not-needed");
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                per_context_metrics: PerContextMetrics::Off,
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
                vec![assoc_op("蔵", "銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state.flush_dirty();

        let entry = state.lookup_named("sake").unwrap();
        assert_eq!(
            entry.disk.lock().sidecar_bytes,
            0,
            "sanity: unmeasured so far"
        );

        state.refresh_disk_usage();

        assert_eq!(
            entry.disk.lock().sidecar_bytes,
            0,
            "with per-context metrics off and no storage quota declared, \
             the sweep must not run at all"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The flip side of the test above: a declared storage quota keeps
    /// the sweep alive even with per-`context` metrics off, because a
    /// growth-write's quota gate reads these same disk numbers
    /// (`gauges.rs:138-142`'s claim).
    #[test]
    fn refresh_disk_usage_runs_when_a_storage_quota_needs_it_even_with_metrics_off() {
        let dir = scratch_dir("quotas-need-disk");
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                per_context_metrics: PerContextMetrics::Off,
                context_quotas: HashMap::from([(
                    test_id("sake"),
                    ContextQuota {
                        storage_bytes: Some(u64::MAX),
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
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();
        assert_eq!(
            entry.disk.lock().sidecar_bytes,
            0,
            "sanity: nothing has swept the disk yet"
        );

        // `flush_dirty`'s own trailing `refresh_disk_usage` call
        // (`engine.rs:54`) is what must not be skipped here — the
        // sidecar it just wrote is only visible on the next sweep.
        state.flush_dirty();

        assert!(
            entry.disk.lock().sidecar_bytes > 0,
            "a declared storage quota must keep the disk sweep alive \
             even with per-context metrics off"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// `gauge_snapshot`'s doc (`gauges.rs:202-217`) documents a
    /// deliberate divergence: a pinned `context`'s bytes count toward the
    /// fleet-wide `taguru_resident_bytes` gauge, but `recount_entry`
    /// (`registry.rs:2671`) zeroes a pinned entry's contribution to the
    /// budget it never competes for. Pin down both halves of that gap
    /// directly, since nothing else asserts it.
    #[test]
    fn gauge_snapshot_counts_a_pinned_context_while_the_budget_sees_none() {
        let dir = scratch_dir("pinned-accounting-gap");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create(
                "sake",
                ContextMeta {
                    pinned: true,
                    ..ContextMeta::default()
                },
            )
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "銘柄", "青嶺", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let snapshot = state.gauge_snapshot();
        assert!(
            snapshot.resident_bytes > 0,
            "a pinned context's graph footprint must still count toward \
             the fleet-wide taguru_resident_bytes gauge"
        );
        assert_eq!(
            state.0.resident_estimate.load(Ordering::Relaxed),
            0,
            "recount_entry zeroes a pinned entry's contribution to the \
             budget — the documented gap between this gauge and the \
             budget's own notion of residency"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn dead_weight_gauges_track_hot_and_cold_contexts() {
        let dir = scratch_dir("dead-weight-gauges");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        assert_eq!(state.context_count(), 1, "one context registered so far");

        let baseline = state.gauge_snapshot();
        assert_eq!(baseline.dead_edges_total, 0);
        assert_eq!(baseline.dead_attributions_total, 0);
        assert_eq!(baseline.arena_slack_total, 0);
        assert_eq!(baseline.unsourced_edges_total, 0);
        assert_eq!(baseline.unsourced_weight_total, 0.0);

        // One sourced association, later retracted outright: one dead
        // edge, one unlinked attribution.
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "廃", "旧", 1.0, Some("x.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            state
                .retract_association(&state.id_of("sake"), "蔵", "廃", "旧")
                .unwrap(),
            Some(1)
        );
        // One sourceless association: pure unsourced weight, nothing else.
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "銘柄", "青嶺", 2.5, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        // One alias registered then withdrawn: its spelling's bytes
        // become arena slack.
        state
            .add_aliases(
                &state.id_of("sake"),
                &BTreeMap::from([("Aomine".to_string(), "蔵".to_string())]),
                &BTreeMap::new(),
            )
            .unwrap()
            .unwrap();
        state
            .remove_aliases(&state.id_of("sake"), &["Aomine".to_string()], &[])
            .unwrap()
            .unwrap();

        let hot = state.gauge_snapshot();
        assert_eq!(hot.dead_edges_total, 1);
        assert_eq!(hot.dead_attributions_total, 1);
        assert_eq!(hot.arena_slack_total, "Aomine".len() as u64);
        assert_eq!(hot.unsourced_edges_total, 1);
        assert_eq!(hot.unsourced_weight_total, 2.5);
        let text = rendered(&state);
        assert!(text.contains("taguru_dead_edges 1"));
        assert!(text.contains("taguru_dead_attributions 1"));
        assert!(text.contains(&format!("taguru_arena_slack_bytes {}", "Aomine".len())));
        assert!(text.contains("taguru_unsourced_edges 1"));
        assert!(text.contains("taguru_unsourced_weight 2.5"));

        // Eviction to cold must not lose the totals — the gauge falls
        // back to the persisted `ContextStats` snapshot.
        let entry = state.lookup_named("sake").unwrap();
        assert!(state.evict_entry("sake", &entry));
        let cold = state.gauge_snapshot();
        assert_eq!(cold.dead_edges_total, hot.dead_edges_total);
        assert_eq!(cold.dead_attributions_total, hot.dead_attributions_total);
        assert_eq!(cold.arena_slack_total, hot.arena_slack_total);
        assert_eq!(cold.unsourced_edges_total, hot.unsourced_edges_total);
        assert_eq!(cold.unsourced_weight_total, hot.unsourced_weight_total);

        let _ = fs::remove_dir_all(dir);
    }

    /// The per-`context` rows (#137) measure disk at flush time — never
    /// at scrape time — carry live counts for hot `contexts` and saved
    /// ones for cold, and `Top(n)` cuts by total disk bytes.
    #[test]
    fn per_context_gauges_measure_at_flush_and_cut_top_n_by_disk() {
        let dir = scratch_dir("per-context-gauges");
        {
            let state = AppState::boot_with(
                dir.clone(),
                usize::MAX,
                None,
                BootOptions {
                    per_context_metrics: PerContextMetrics::All,
                    ..BootOptions::default()
                },
            )
            .unwrap();
            state
                .create("big", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .create(
                    "small",
                    ContextMeta {
                        pinned: true,
                        ..ContextMeta::default()
                    },
                )
                .map_err(|_| "create")
                .unwrap();
            let seed: Vec<_> = (0..200)
                .map(|index| {
                    assoc_op(
                        &format!("subject-{index}"),
                        "label",
                        &format!("object-{index}"),
                        1.0,
                        Some("s.md"),
                    )
                })
                .collect();
            state
                .add_associations(&state.id_of("big"), seed, Deadline::unbounded())
                .unwrap()
                .unwrap();
            state
                .add_associations(
                    &state.id_of("small"),
                    vec![assoc_op("a", "l", "b", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();

            // Before any flush: the images EXIST on disk (create
            // persisted them after the boot sweep ran), yet the disk
            // gauges still read zero — the behavioral proof that a
            // scrape never stats the data directory.
            let before = state.gauge_snapshot();
            assert_eq!(before.per_context.len(), 2);
            let row = |snapshot: &GaugeSnapshot, name: &str| -> ContextGaugeRow {
                snapshot
                    .per_context
                    .iter()
                    .find(|row| row.name == name)
                    .unwrap()
                    .clone()
            };
            assert!(
                fs::metadata(image_path(&dir, &state.stem_of("big").unwrap()))
                    .unwrap()
                    .len()
                    > 0
            );
            let big = row(&before, "big");
            assert_eq!(big.disk_image_bytes, 0);
            // Hot rows: live counts and real residency.
            assert_eq!(big.associations, 200);
            assert_eq!(big.sources, 1);
            assert!(big.resident_bytes > 0);
            assert!(!big.pinned);
            assert!(row(&before, "small").pinned);

            // The flush sweep publishes the real file sizes — the very
            // bytes `to_bytes()` staged, which is also `estimate`'s
            // measuring stick.
            state.flush_dirty();
            let after = state.gauge_snapshot();
            let big = row(&after, "big");
            let image_len = fs::metadata(image_path(&dir, &state.stem_of("big").unwrap()))
                .unwrap()
                .len();
            assert_eq!(big.disk_image_bytes, image_len);
            assert!(big.disk_sidecar_bytes > 0, "the meta sidecar has bytes");
            assert!(
                big.disk_total_bytes() > row(&after, "small").disk_total_bytes(),
                "200 associations outweigh 1"
            );
        }
        // Reboot with Top(1): the cut keeps the bigger context, and the
        // cold row's counts come from the saved stats snapshot.
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                per_context_metrics: PerContextMetrics::Top(1),
                ..BootOptions::default()
            },
        )
        .unwrap();
        let snapshot = state.gauge_snapshot();
        assert_eq!(snapshot.per_context.len(), 1, "Top(1) cut to one row");
        let row = &snapshot.per_context[0];
        assert_eq!(row.name, "big");
        assert_eq!(row.associations, 200, "cold counts read the sidecar");
        assert_eq!(row.resident_bytes, 0, "a cold context holds nothing");
        assert!(row.disk_image_bytes > 0, "the boot sweep seeded disk sizes");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cache_budget_accounts_for_resident_passage_text() {
        let dir = scratch_dir("passage-budget");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let before = state.gauge_snapshot().resident_bytes;
        let mut passages = BTreeMap::new();
        passages.insert("大きな段落".to_string(), "あ".repeat(300_000));
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        let after = state.gauge_snapshot().resident_bytes;
        assert!(
            after >= before + 900_000,
            "resident passage text must count against the budget \
             (before {before}, after {after})"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn passages_wal_bytes_stays_correct_after_eviction() {
        let dir = scratch_dir("passages-wal-gauge");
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
        assert!(
            state.gauge_snapshot().passages_wal_bytes > 0,
            "a freshly written passage log must show up as pending"
        );

        let entry = state.lookup_named("sake").unwrap();
        assert!(state.evict_entry("sake", &entry));
        // `evict_entry` compacts the store on the way down and caches
        // the resulting (now-zero) pending-log size on `EntryInner`;
        // the gauge must read that cached value rather than going
        // blind — or re-`stat`ing the log — once the context is cold.
        assert_eq!(
            state.gauge_snapshot().passages_wal_bytes,
            0,
            "eviction compacts the log, and the gauge must reflect that while cold"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The sidecar lane is the exact six-file sum — meta, sources,
    /// gloss vectors, paragraph vectors, BM25, schema — pinned against
    /// the files' own sizes with every one present and nonzero.
    #[test]
    fn disk_usage_sums_the_six_sidecar_files_exactly() {
        let dir = scratch_dir("gauges-sidecar-sum");
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let embedder = std::sync::Arc::new(crate::registry::test_support::MockEmbeddings::fruity(
            &calls,
        )) as std::sync::Arc<dyn crate::embedding::EmbeddingProvider>;
        // Per-context metrics ON: with them Off the disk sweep is
        // skipped entirely and this test would assert on zeros.
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            Some(embedder),
            BootOptions {
                embed_passages: true,
                passage_vector_limit: 20_000,
                per_context_metrics: crate::metrics::PerContextMetrics::All,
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
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let mut passages = std::collections::BTreeMap::new();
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
        state.note_read(&state.id_of("sake"), true);
        state.persist_usage();
        // The eviction persists every dirty sidecar (index, usage,
        // meta) on the way down.
        let entry = state.lookup_named("sake").unwrap();
        assert!(state.evict_entry("sake", &entry));
        // The legacy sources file is cleanup-only in current code, and
        // no schema was ever installed on this context — both planted
        // directly, the way the sweep tests do, so the lane sum has
        // all six files nonzero (#562 item 3: schema used to be
        // missing from this sum entirely).
        fs::write(
            sources_path(&dir, &state.stem_of("sake").unwrap()),
            br#"{"ghost":"legacy sources"}"#,
        )
        .unwrap();
        fs::write(
            schema_path(&dir, &state.stem_of("sake").unwrap()),
            br#"{"ghost":"legacy schema"}"#,
        )
        .unwrap();

        state.refresh_disk_usage();
        let len = |path: std::path::PathBuf| fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
        let stem = state.stem_of("sake").unwrap();
        let parts = [
            ("meta", len(meta_path(&dir, &stem))),
            ("sources", len(sources_path(&dir, &stem))),
            ("vectors", len(vectors_path(&dir, &stem))),
            ("pvectors", len(pvectors_path(&dir, &stem))),
            ("bm25", len(bm25_path(&dir, &stem))),
            ("schema", len(schema_path(&dir, &stem))),
        ];
        for (part, bytes) in parts {
            assert!(bytes > 1, "the {part} sidecar must be nonzero for this pin");
        }
        let expected: u64 = parts.iter().map(|&(_, bytes)| bytes).sum();
        assert_eq!(
            entry.disk.lock().sidecar_bytes,
            expected,
            "the sidecar lane must be the exact six-file sum"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// #562 item 3: a schema document's bytes must count toward a
    /// declared storage quota's `used`, not just the disk gauge —
    /// before the fix, `refresh_disk_usage` never stated the file, so
    /// a `context` could grow past a ceiling that on-disk bytes alone
    /// would have crossed, as long as a schema file accounted for the
    /// difference.
    #[test]
    fn schema_bytes_count_toward_the_storage_quota() {
        fn schema_document() -> schema::SchemaDocument {
            schema::SchemaDocument {
                record_type: schema::SchemaType::Schema,
                version: Some(crate::format::FORMAT_VERSION.to_string()),
                mode: schema::SchemaMode::Strict,
                closed_labels: false,
                types: BTreeMap::from([("Brewery".to_string(), schema::TypeDef::default())]),
                relations: BTreeMap::new(),
            }
        }

        // Measure a same-shaped context's disk footprint WITH a schema
        // installed, in a throwaway directory, then subtract exactly
        // the schema file's own length: `put_schema` also grows the
        // meta sidecar itself (the digest field, `schema_digest:
        // Some(hex)`), so a ceiling derived from a plain
        // before/after-`put_schema` comparison would cross even
        // without item 3's fix — the digest growth alone could be
        // enough. Subtracting the schema file's own bytes back out of
        // the post-`put_schema` total isolates exactly what item 3
        // adds to the sum, decoupled from the digest field's own
        // growth. The quota below must be declared at boot, before
        // this test installs a schema, so this has to come from a
        // prediction in a throwaway probe rather than a mid-test
        // reboot (which would mean writing a schema file without going
        // through `put_schema`'s digest bookkeeping — exactly the
        // corrupt-sidecar shape ADR 0009 §5.2's boot-time digest check
        // refuses to boot through).
        let probe_dir = scratch_dir("gauges-schema-quota-probe");
        let (baseline, schema_len) = {
            let state = AppState::boot_with(
                probe_dir.clone(),
                usize::MAX,
                None,
                BootOptions {
                    per_context_metrics: PerContextMetrics::All,
                    ..BootOptions::default()
                },
            )
            .unwrap();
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
            // Flush truncates the WAL and refreshes the disk snapshot,
            // so `used` below is exactly image + sidecars — no live
            // WAL lane to muddy the before/after comparison.
            state.flush_dirty();
            state
                .put_schema(
                    &state.id_of("sake"),
                    schema::install(schema_document()).unwrap(),
                )
                .unwrap()
                .unwrap();
            state.refresh_disk_usage();
            let entry = state.lookup_named("sake").unwrap();
            let disk = *entry.disk.lock();
            let total = disk.image_bytes + disk.passages_bytes + disk.sidecar_bytes;
            let schema_len = fs::metadata(schema_path(&probe_dir, &state.stem_of("sake").unwrap()))
                .unwrap()
                .len();
            (total - schema_len, schema_len)
        };
        let _ = fs::remove_dir_all(&probe_dir);
        assert!(
            schema_len > 1,
            "sanity: the installed schema document must be more than a byte"
        );

        // A ceiling only reachable by counting the schema file's own
        // bytes: strictly more than everything else (image, sidecars
        // including the digest-inflated meta) combined.
        let ceiling = baseline + 1;
        let dir = scratch_dir("gauges-schema-quota");
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                context_quotas: HashMap::from([(
                    test_id("sake"),
                    ContextQuota {
                        storage_bytes: Some(ceiling),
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
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state.flush_dirty();
        assert_eq!(
            state.storage_quota_refusal(&state.id_of("sake")),
            None,
            "the same content without a schema must stay under the ceiling"
        );

        state
            .put_schema(
                &state.id_of("sake"),
                schema::install(schema_document()).unwrap(),
            )
            .unwrap()
            .unwrap();
        state.refresh_disk_usage();
        assert!(
            state.storage_quota_refusal(&state.id_of("sake")).is_some(),
            "the schema file's bytes must be enough to cross a ceiling \
             set just above the pre-schema total"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// #562 item 4: a stat failure other than "file absent" — a
    /// permission error, EIO, or (forced here) a symlink loop — must
    /// not be silently treated as zero bytes. `.unwrap_or(0)` used to
    /// do exactly that, letting a storage quota look like it still had
    /// headroom on the lane that actually failed to stat. The fix
    /// keeps that lane's last-known size instead and counts the
    /// failure, so a quota stays fail-closed rather than fail-open.
    #[test]
    #[cfg(unix)]
    fn a_disk_stat_failure_keeps_the_last_snapshot_and_counts_it() {
        let dir = scratch_dir("gauges-stat-failure");
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                per_context_metrics: PerContextMetrics::All,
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
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state.flush_dirty();
        let entry = state.lookup_named("sake").unwrap();
        let before = *entry.disk.lock();
        assert!(
            before.sidecar_bytes > 0,
            "sanity: the meta sidecar must already be nonzero before the fault"
        );

        // A self-referencing symlink at the meta lane: `fs::metadata`
        // reports ELOOP, not NotFound.
        let meta = meta_path(&dir, &state.stem_of("sake").unwrap());
        fs::remove_file(&meta).unwrap();
        std::os::unix::fs::symlink(&meta, &meta).unwrap();

        state.refresh_disk_usage();
        let after = *entry.disk.lock();
        assert_eq!(
            after.image_bytes, before.image_bytes,
            "a stat failure on one lane must not touch another lane's snapshot"
        );
        assert_eq!(
            after.sidecar_bytes, before.sidecar_bytes,
            "a stat failure must keep the failed lane's last-known size, not zero it"
        );
        assert!(
            rendered(&state).contains("taguru_disk_stat_failures_total 1"),
            "a stat failure other than NotFound must be counted"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// End-to-end wiring for issue #563 item 4's three signals, through
    /// the real refresh path rather than the semaphore in isolation
    /// (`concurrency.rs`'s own tests cover the mechanism). `embed_parallel:
    /// 1` leaves exactly one slot: `context` "a" occupies it for the
    /// whole of `SlowEmbeddings`'s 150ms, so `context` "b" — starting
    /// 30ms in, on its own thread with only a 100ms budget — is
    /// provably queued (`_waits_total`, and the live `embed_slot_waiters`
    /// gauge sampled while "b" is still blocked) and provably still
    /// queued when its own deadline passes (`_timeouts_total`), both
    /// well before "a" would ever release. By the time both calls have
    /// returned,
    /// nothing is left queued, so the live gauge reads back to zero.
    #[test]
    fn embed_slot_metrics_render_a_queued_wait_and_a_forced_timeout() {
        let dir = scratch_dir("gauges-embed-slot");
        let in_flight = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let embedder = Some(
            std::sync::Arc::new(crate::registry::test_support::SlowEmbeddings {
                in_flight: std::sync::Arc::clone(&in_flight),
                peak: std::sync::Arc::clone(&peak),
            }) as std::sync::Arc<dyn crate::embedding::EmbeddingProvider>,
        );
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            embedder,
            BootOptions {
                embed_parallel: 1,
                ..BootOptions::default()
            },
        )
        .unwrap();
        for name in ["a", "b"] {
            state
                .create(name, ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .add_associations(
                    &state.id_of(name),
                    vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
        }

        let holder = state.clone();
        let handle = std::thread::spawn(move || {
            holder.refresh_embeddings(&holder.id_of("a"), Deadline::unbounded())
        });
        // Long enough that "a" has certainly acquired the only permit
        // (a near-instant fast-path grant) before "b" ever tries.
        std::thread::sleep(std::time::Duration::from_millis(30));

        // "b" also runs on its own thread: sampling the live gauge only
        // after this call RETURNS would pass even if
        // `embed_slot_waiters` were hardcoded to 0, since by then
        // nothing is queued either way. A 100ms budget still expires
        // well before "a" releases at ~150ms.
        let waiter = state.clone();
        let b_handle = std::thread::spawn(move || {
            waiter.refresh_embeddings(
                &waiter.id_of("b"),
                Deadline::after(std::time::Duration::from_millis(100)),
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(
            state.embed_slot_waiters(),
            1,
            "\"b\" must show up as queued while it is still blocked on the one slot \"a\" holds"
        );

        let timed_out = b_handle.join().unwrap();
        assert!(
            matches!(timed_out, Some(Err(_))),
            "\"b\" must give up once its own deadline passes, long before \"a\" \
             releases the only slot at ~150ms: {timed_out:?}"
        );

        handle
            .join()
            .unwrap()
            .expect("\"a\" held the fast-path permit and must still succeed")
            .expect("\"a\"'s refresh itself must succeed");

        let body = rendered(&state);
        assert!(
            body.contains("taguru_embed_slot_waits_total 1"),
            "\"b\" missed the fast path and had to queue: {body}"
        );
        assert!(
            body.contains("taguru_embed_slot_timeouts_total 1"),
            "\"b\" never got a permit before its deadline: {body}"
        );
        assert!(
            body.contains("taguru_embed_slot_waiters 0"),
            "both calls have returned; nothing should still read as queued: {body}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The scrape's residency numbers are exact sums — the fleet
    /// total and the per-`context` row both equal hot graph plus the
    /// four cached stores, and the unsourced-weight total equals the
    /// weight actually carried.
    #[test]
    fn gauge_snapshot_residency_and_unsourced_weight_are_exact() {
        let dir = scratch_dir("gauges-exact-sums");
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let embedder = std::sync::Arc::new(crate::registry::test_support::MockEmbeddings::fruity(
            &calls,
        )) as std::sync::Arc<dyn crate::embedding::EmbeddingProvider>;
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            Some(embedder),
            BootOptions {
                embed_passages: true,
                passage_vector_limit: 20_000,
                per_context_metrics: crate::metrics::PerContextMetrics::All,
                ..BootOptions::default()
            },
        )
        .unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // A sourceless association carries unsourced weight.
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 2.5, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let mut passages = std::collections::BTreeMap::new();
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
        let graph = {
            let inner = entry.inner.read();
            let Slot::Hot(context) = &inner.slot else {
                panic!("the writes above leave the slot hot");
            };
            context.footprint() as u64
        };
        let cache = entry.vectors_footprint() as u64
            + entry.passages_footprint() as u64
            + entry.bm25_footprint() as u64
            + entry.passage_vectors_footprint() as u64;
        assert!(graph > 1 && cache > 1);

        let snapshot = state.gauge_snapshot();
        assert_eq!(
            snapshot.resident_bytes,
            graph + cache,
            "the fleet total is the exact sum"
        );
        assert!(
            (snapshot.unsourced_weight_total - 2.5).abs() < 1e-9,
            "{}",
            snapshot.unsourced_weight_total
        );
        let row = snapshot
            .per_context
            .iter()
            .find(|row| row.name == "sake")
            .expect("per-context rows are on");
        assert_eq!(
            row.resident_bytes,
            graph + cache,
            "the row repeats the same exact sum"
        );

        let _ = fs::remove_dir_all(dir);
    }
}
