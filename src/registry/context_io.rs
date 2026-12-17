use super::*;

impl AppState {
    /// One `context`'s current revision counters, or `None` for an
    /// unknown or deleted `context` — what the `group` fingerprint hashes
    /// per member, without loading anything.
    pub fn context_revision(&self, id: &str) -> Option<ContextRevision> {
        let entry = self.lookup_id(id)?;
        let inner = entry.read_unless_deleted()?;
        Some(entry.revision_snapshot(&inner))
    }

    /// The routing directory: every `context`'s name, description, policy,
    /// residency, and stats, in name order. For large registries, prefer
    /// [`AppState::directory_page`], which seeks a page in O(log n + k)
    /// instead of describing every entry on every call.
    pub fn directory(&self) -> Vec<DirectoryEntry> {
        // Handles cloned under one short registry lock, described
        // after it drops — an entry's `inner` lock is never taken
        // while the registry lock is held. `(name, id)` order comes
        // from the name index; a rename that lands between the clone
        // and `describe_entry` changes the row's name but not its
        // place in this listing, the same lag a paged listing has.
        let handles: Vec<(String, Arc<Entry>)> = {
            let registry = self.0.registry.read();
            registry
                .iter_named()
                .map(|(name, entry)| (name.clone(), Arc::clone(entry)))
                .collect()
        };
        handles
            .into_iter()
            .filter_map(|(name, entry)| describe_entry(name, &entry))
            .collect()
    }

    /// One name-ordered page of the routing directory plus the
    /// cursor-independent total, seeked in O(log n + k) against the
    /// `BTreeMap`-backed registry — the paged sibling of
    /// [`AppState::directory`]. Cuts the page under the registry lock
    /// (cloning only `Arc` handles, same as [`AppState::snapshot`]) and
    /// describes the survivors after dropping it: a `context`'s
    /// `Entry::inner` lock must never be taken while the registry lock
    /// is held, the same ordering `directory`/`lookup` already keep.
    /// A page can come back shorter than `limit` if a `context` in it is
    /// deleted in the instant between the seek and [`describe_entry`]
    /// reading its slot — the same race `directory` already tolerates.
    /// If EVERY entry in the seek window loses that race, re-seek past
    /// it instead of reporting an empty page: callers (the SDKs' `iter`
    /// helpers among them) treat an empty page as the end of the
    /// directory, so returning one while later entries still exist
    /// would truncate the walk. Each retry's `after` strictly advances,
    /// so this terminates in at most `total` iterations. `limit` is
    /// assumed at least 1 for a related reason: `take(limit)` on `0`
    /// yields an empty slice on the FIRST pass regardless of how many
    /// entries exist past `after`, which is indistinguishable from the
    /// real end of the directory to the very callers this paragraph
    /// just described — callers page through `api::clamp_page`, never
    /// the unfloored `api::clamp`, so that `0` never reaches here.
    pub fn directory_page(
        &self,
        after: Option<&str>,
        after_id: Option<&str>,
        limit: usize,
    ) -> (usize, Vec<DirectoryEntry>) {
        let mut after = after.map(str::to_string);
        let mut after_id = after_id.map(str::to_string);
        loop {
            let (total, slice) = {
                let registry = self.0.registry.read();
                let slice: Vec<(String, Arc<Entry>)> =
                    registry.range_named(after.as_deref(), after_id.as_deref(), limit);
                (registry.len(), slice)
            };
            let Some((last_name, last_id)) = slice
                .last()
                .map(|(name, entry)| (name.clone(), entry.id.clone()))
            else {
                return (total, Vec::new());
            };
            let page: Vec<DirectoryEntry> = slice
                .into_iter()
                .filter_map(|(name, entry)| describe_entry(name, &entry))
                .collect();
            if !page.is_empty() {
                return (total, page);
            }
            after = Some(last_name);
            after_id = Some(last_id);
        }
    }

    /// One directory row by id, or `None` for an unknown `context` —
    /// `GET /contexts/{id}`'s read.
    pub fn directory_entry_by_id(&self, id: &str) -> Option<DirectoryEntry> {
        let entry = self.lookup_id(id)?;
        let name = entry.read_unless_deleted()?.name.clone();
        describe_entry(name, &entry)
    }

    /// One directory row by display name, or `None` for an unknown OR
    /// ambiguous name. No production caller addresses a context by name
    /// any more (#965 retired the import header's); the test suites
    /// still look contexts up this way because their fixtures name them.
    #[cfg(test)]
    pub fn directory_entry(&self, name: &str) -> Option<DirectoryEntry> {
        let entry = self.lookup_named(name)?;
        describe_entry(name.to_string(), &entry)
    }

    /// Whether a `context` is registered under `id` — the import
    /// header's existence test (#965): an exact id lookup, so unlike a
    /// name lookup it has no ambiguous case.
    pub fn context_id_exists(&self, id: &str) -> bool {
        self.lookup_id(id).is_some()
    }
}

impl AppState {
    /// Materializes everything one `context`'s export stream renders
    /// from — graph, aliases, meta, passages — under a single fence.
    /// The graph half is read under `inner` (shared when hot,
    /// exclusive across a cold load), which every graph write also
    /// takes exclusively, so the associations and the passage
    /// snapshot cannot shear against a retraction or a batch apply.
    /// A concurrent passage store (which runs under the SHARED fence)
    /// can still land between the two — the passage text may be
    /// newer than the graph, never torn within one source.
    ///
    /// Cost note, like `compact_context`: the whole graph is walked and
    /// materialized into owned strings while the (shared) fence is held,
    /// so on a large `context` writers to THAT `context` wait out the
    /// materialization. It is a per-`context` stall, off the async runtime
    /// (`block_in_place` at the HTTP layer); a streaming, lock-light
    /// export is future work, not a v1 promise.
    pub fn export_context(
        &self,
        id: &str,
        deadline: Deadline,
    ) -> Result<crate::export::ExportSnapshot, AccessError> {
        let entry = self.resolved_id(id)?;
        let stem = entry.id.clone();
        // Fast path: already resident, shared lock (mirrors read_context).
        {
            let inner = entry.inner.read();
            match &inner.slot {
                Slot::Hot(context) => {
                    self.0.metrics.record_cache_hit();
                    let snapshot = self.export_snapshot(&entry, &stem, &inner, context, deadline);
                    drop(inner);
                    // The `?` skips touch/enforce_budget on a failure
                    // (an expired deadline, or the passage store's own
                    // load failing), matching the slow path just below
                    // — a repeatedly-failing export must not keep
                    // bumping a broken entry's LRU recency merely
                    // because it happened to already be hot.
                    let snapshot = snapshot?;
                    self.touch(&entry);
                    self.enforce_budget(&entry.id);
                    return Ok(snapshot);
                }
                Slot::Deleted => return Err(AccessError::NotFound),
                Slot::Cold => {}
            }
        }
        // Slow path: load under the exclusive lock, as read_context does.
        // The `?` skips touch/enforce_budget on a load failure, matching
        // read_context and compact_context — a repeatedly-failing export
        // must not keep bumping a broken entry's LRU recency.
        let snapshot = offload(|| {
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
            self.export_snapshot(&entry, &stem, &inner, hot_context(&inner), deadline)
        })?;
        self.touch(&entry);
        self.enforce_budget(&entry.id);
        Ok(snapshot)
    }

    /// The materialization inside [`AppState::export_context`]'s fence.
    /// Lock order: the caller holds `inner`; `entry_passages` takes
    /// `passages` — the documented `inner` → `passages` order.
    ///
    /// `deadline` is checked once, before any of it — not inside
    /// `context.query_any(&[], &[], &[])` below, which collects every
    /// association up front (its all-wildcard fast path), so a deadline
    /// that is already tight when this is called cannot shorten that
    /// initial O(edges) collection (the same limitation documented on
    /// [`Context::compacted`]).
    fn export_snapshot(
        &self,
        entry: &Entry,
        stem: &str,
        inner: &EntryInner,
        context: &Context,
        deadline: Deadline,
    ) -> Result<crate::export::ExportSnapshot, AccessError> {
        if deadline.expired() {
            return Err(AccessError::DeadlineExceeded);
        }
        let (passages, annotations) = self
            .entry_passages(entry, stem)
            .map_err(|error| AccessError::Load(format!("passage store: {error}")))?
            .snapshot_with_annotations();
        let owned = |pairs: Vec<(&str, &str)>| -> Vec<(String, String)> {
            pairs
                .into_iter()
                .map(|(alias, canonical)| (alias.to_string(), canonical.to_string()))
                .collect()
        };
        Ok(crate::export::ExportSnapshot {
            name: inner.name.clone(),
            meta: inner.meta.clone(),
            associations: context.query_any(&[], &[], &[]),
            concept_aliases: owned(context.concept_aliases()),
            label_aliases: owned(context.label_aliases()),
            schema: inner
                .schema
                .as_deref()
                .map(|installed| installed.document().clone()),
            passages,
            annotations,
        })
    }

    /// Rebuilds one `context`'s image without its dead weight — the
    /// append-only storage's accumulated retracted edges, unlinked
    /// attributions, and arena slack (see [`Context::compacted`]) —
    /// and publishes the fresh image before anything can see it. Runs
    /// under the `context`'s exclusive lock for the rebuild AND the
    /// publish: requests to THIS `context` wait; every other `context`
    /// is untouched.
    ///
    /// The publish must land before the lock drops. A write admitted
    /// after the swap is validated against the compacted graph (an
    /// alias the rebuild dropped no longer resolves), but a crash
    /// before the compacted image is durable recovers the OLD image
    /// plus the whole log — and replays that write against a graph it
    /// was never checked against, to a different result or a replay
    /// refusal. Publishing first makes the swap and its durability one
    /// step: if the image cannot be written, the `context` keeps its
    /// previous image and nothing changes (`image_persisted: false`,
    /// the numbers describe the rebuild that was not applied).
    ///
    /// The one failure that is NOT "nothing changed": the image rename
    /// landed and only its directory fsync failed
    /// ([`crate::storage::is_published_unsynced`]). The compacted image
    /// is then the file every later load boots, so memory follows it —
    /// swapped exactly as on success, keeping live writes and their
    /// replay on one graph — but the call still answers
    /// `image_persisted: false`, the entry stays dirty so the next
    /// flush re-publishes the image durably, and the log is kept (it
    /// is replay-inert behind the image's watermark, and the only
    /// recovery if power loss drops the undurable rename).
    pub fn compact_context(
        &self,
        id: &str,
        deadline: Deadline,
    ) -> Result<CompactOutcome, AccessError> {
        let entry = self.resolved_id(id)?;
        let (bytes_before, bytes_after, stats, image_persisted) = offload(|| {
            let mut guard = entry.lock_unless_deleted().ok_or(AccessError::NotFound)?;
            let inner = &mut *guard;
            ensure_hot(
                &self.0.data_dir,
                &entry.id,
                inner,
                &self.0.metrics,
                self.0.hydrator.as_deref(),
            )
            .map_err(AccessError::Load)?;
            let context = hot_context(inner);
            let bytes_before = context.footprint();
            let (mut fresh, stats) =
                context
                    .compacted(deadline)
                    .map_err(|failure| match failure {
                        CompactionError::Full(full) => {
                            AccessError::Load(format!("compaction refused: {full}"))
                        }
                        CompactionError::DeadlineExceeded => AccessError::DeadlineExceeded,
                    })?;
            // Config the image never carries, re-applied exactly as a
            // load would. The watermark is everything logged so far —
            // what memory holds under this lock, and what the image
            // about to publish reflects — the same one a flush bakes in.
            let watermark = inner.wal_seq.saturating_sub(1);
            fresh.set_applied_seq(watermark);
            fresh.set_dice_floor(inner.meta.dice_floor);
            let bytes_after = fresh.footprint();
            let fresh_stats = ContextStats::of(&fresh);
            let saved = save_files(
                &self.0.data_dir,
                &entry.id,
                &inner.name,
                &inner.meta,
                &fresh_stats,
                &entry.usage.snapshot(),
                entry.revision_snapshot(inner),
                inner.schema_digest.as_deref(),
                &fresh,
            );
            let durable = match saved {
                Ok(()) => true,
                // The image rename landed; only its directory fsync
                // failed. The compacted image is what every later load
                // boots, so it is the published one: keeping the old
                // graph live would validate the next write (through an
                // alias the rebuild dropped, say) against a graph its
                // replay never sees again. Swap below as on success.
                //
                // One synchronous retry first: a transient failure then
                // costs nothing. Only if the retry fails too does the
                // rename stay at risk of a power loss — and writes stop
                // (`publish_unsynced`) until a later publish lands
                // durably, so none is validated against a graph the
                // disk may not keep.
                Err(error) if crate::storage::is_published_unsynced(&error) => {
                    match crate::storage::resync_published(&image_path(&self.0.data_dir, &entry.id))
                    {
                        Ok(()) => true,
                        Err(retry_error) => {
                            tracing::warn!(
                                context = %id, save_error = %error,
                                resync_error = %retry_error,
                                "compacted image published but its directory fsync failed \
                                 twice; the context runs on the compacted image and refuses \
                                 writes until the next flush re-publishes it durably"
                            );
                            false
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        context = %id, save_error = %error,
                        "{}",
                        unpersisted_compact_warning(false).unwrap_or_default()
                    );
                    // `save_files` lands the sidecar first: an image
                    // that failed after it (a full disk refuses the big
                    // write, not the small one) leaves the sidecar
                    // describing the compacted graph — near-zero dead
                    // weight a cold read would trust, dropping this
                    // context from every compaction sweep. Put the
                    // previous context's account back; best effort, the
                    // next flush rewrites it anyway.
                    let previous_stats = ContextStats::of(hot_context(inner));
                    if let Err(restore_error) = write_meta(
                        &self.0.data_dir,
                        &entry.id,
                        &inner.name,
                        &inner.meta,
                        &previous_stats,
                        &entry.usage.snapshot(),
                        entry.sidecar_revision(inner, self.0.wal_enabled),
                        inner.schema_digest.as_deref(),
                    ) {
                        tracing::warn!(
                            context = %id, restore_error = %restore_error,
                            "sidecar not restored after the failed compaction publish"
                        );
                    }
                    return Ok((bytes_before, bytes_after, stats, false));
                }
            };
            inner.slot = Slot::Hot(Box::new(fresh));
            // A flush that staged the pre-compaction image while this
            // rebuilt must back off rather than publish over it.
            inner.image_generation += 1;
            // Compaction physically drops what `graph_revision` alone
            // cannot express: retracted edges and orphaned aliases stop
            // appearing in query_any's output, but the revision counter
            // does not move (nothing was written). Without a fresh
            // identity, a retrieval-cache key minted before this compact
            // stays valid and keeps answering with content this context
            // no longer holds — the same "content switches lineage under
            // an unmoved revision" shape a replica refresh guards against
            // (see `replication.rs`'s `cache_identity` bump).
            inner.invalidate_cache_identity();
            inner.stats = fresh_stats;
            inner.published_graph_revision = inner.graph_revision;
            if durable {
                // The published image covers everything logged: clean,
                // and the log is replay-inert behind its watermark.
                entry.dirty.store(false, Ordering::Relaxed);
                let name = inner.name.clone();
                self.truncate_wal(&name, &entry.id, inner);
            } else {
                // Durability unconfirmed: dirty makes the next flush
                // re-publish (and fsync) this image, and writes wait for
                // it. The log stays — replay-inert behind the image's
                // watermark if the rename survives, the whole history if
                // power loss drops it.
                entry.dirty.store(true, Ordering::Relaxed);
                inner.publish_unsynced = true;
            }
            self.recount_entry(inner);
            Ok((bytes_before, bytes_after, stats, durable))
        })?;
        // The passage log's own dead weight (#437): a retracted
        // source's text lives on in the log as bytes behind a
        // tombstone until the log's size-triggered compaction happens
        // to run. This endpoint is the operator's explicit "drop what
        // was withdrawn," so the passage log joins the graph image in
        // it — "retract, then compact" erases a document from both
        // stores. Outside the entry's write lock (the store takes its
        // own writer mutex under the shared fence); guarded on the
        // watermark so a context with no passage history ever doesn't
        // get store files minted just to compact nothing. A failure
        // warns rather than failing the call: the graph compaction
        // above already succeeded, and the log's own cap-triggered
        // compaction remains the backstop.
        let passages_compacted = entry
            .read_unless_deleted()
            .map(|_fence| {
                self.compact_entry_passages(&entry, id, |store| store.compact().map(|()| true))
            })
            .unwrap_or(false);
        let outcome = CompactOutcome {
            bytes_before,
            bytes_after,
            dead_edges: stats.dead_edges,
            aliases_dropped: stats.aliases_dropped,
            image_persisted,
            passages_compacted,
        };
        self.touch(&entry);
        self.enforce_budget(&entry.id);
        Ok(outcome)
    }

    /// The passage-log half of [`Self::compact_context`] alone,
    /// threshold-gated: folds the `context`'s passage log into its
    /// snapshot when the pending log outgrew both `floor_bytes` and
    /// the snapshot itself, and touches nothing else — no graph
    /// rebuild, no image rewrite. For short-lived offline hosts
    /// (taguru-code's sync, issue #452) that exit before the store's
    /// own write-path trigger (4 MiB floor, server-tuned) or an
    /// eviction would ever compact, so the log cannot ratchet toward
    /// that floor across runs. Returns whether a compaction ran;
    /// failures warn and report false, same posture as
    /// [`Self::compact_context`]'s passage half — the caller's write
    /// already succeeded, and the write path's cap trigger remains
    /// the backstop. A replica never compacts (the snapshot and log
    /// are manifest-owned files, same rule eviction follows).
    #[allow(dead_code)] // consumed by taguru-code's sync; the server's own triggers (write path, eviction) never need it
    pub fn compact_passages_if_worthwhile(&self, name: &str, floor_bytes: u64) -> bool {
        if self.is_replica() {
            return false;
        }
        let Some(entry) = self.lookup_named(name) else {
            return false;
        };
        let Some(_fence) = entry.read_unless_deleted() else {
            return false;
        };
        self.compact_entry_passages(&entry, name, |store| {
            store.compact_if_log_outgrew_snapshot(floor_bytes)
        })
    }

    /// The passage half of compaction, shared by
    /// [`Self::compact_context`] and [`Self::compact_passages_if_worthwhile`]
    /// so the watermark guard and both warning wordings cannot drift
    /// the way they had (issue #588): a `context` with no passage
    /// history ever must not get store files minted just to compact
    /// nothing, and `compact` failing warns rather than propagating —
    /// the caller's own work (a graph compaction, a write) already
    /// succeeded, and the log's own size-triggered compaction remains
    /// the backstop. Runs under the caller's already-held fence;
    /// `compact` is the one thing that differs between the two
    /// callers (an unconditional rewrite vs. a threshold-gated one).
    fn compact_entry_passages(
        &self,
        entry: &Entry,
        name: &str,
        compact: impl FnOnce(&crate::passages::PassageStore) -> io::Result<bool>,
    ) -> bool {
        match self.entry_passages(entry, &entry.id) {
            Ok(store) if store.watermark() > 0 => match compact(&store) {
                Ok(ran) => ran,
                Err(error) => {
                    // Never named `error`: tracing-opentelemetry
                    // special-cases that exact field into an exception
                    // event and (by default) an ERROR span status,
                    // which would color the whole request ERROR for a
                    // call whose graph compaction already succeeded
                    // (ADR 0008 §9).
                    tracing::warn!(
                        context = %name, reason = %error,
                        "passage log not compacted (the size cap remains the backstop)"
                    );
                    false
                }
            },
            Ok(_) => false,
            Err(error) => {
                tracing::warn!(
                    context = %name, reason = %error,
                    "passage store unavailable during compact; log left as is"
                );
                false
            }
        }
    }

    /// Every `context` whose dead ratio strictly exceeds
    /// `min_dead_ratio`, worst first — read from each entry's existing
    /// bookkeeping ([`Context::dead_ratio`] while hot, the cached
    /// sidecar snapshot's while cold); nothing is loaded or rebuilt
    /// just to be asked whether it qualifies. Shared by the manual
    /// maintenance sweep and the flusher's auto-compaction so the two
    /// can never disagree about what "needs compacting" means.
    fn compaction_candidates(&self, min_dead_ratio: f64) -> Vec<(String, f64)> {
        let mut candidates: Vec<(String, f64)> = self
            .snapshot()
            .into_iter()
            .filter_map(|entry| {
                let inner = entry.inner.read();
                let ratio = match &inner.slot {
                    Slot::Hot(context) => context.dead_ratio(),
                    Slot::Cold => inner.stats.dead_ratio(),
                    Slot::Deleted => return None,
                };
                // NaN (a malformed `min_dead_ratio`) makes every
                // comparison false, so the sweep simply selects nothing
                // rather than mis-selecting. Candidates carry the ID —
                // what `compact_context` takes and what the flusher's
                // skip set keys on (rename-stable, duplicate-safe).
                (ratio > min_dead_ratio).then_some((entry.id.clone(), ratio))
            })
            .collect();
        candidates.sort_by(|a, b| b.1.total_cmp(&a.1));
        candidates
    }

    /// The ratio-triggered auto-compaction's selection half (issue
    /// #135): the worst-ratio `context` past the configured trigger that
    /// is not in `skip`, or `None` — always `None` while the feature
    /// is off. `skip` holds the `contexts` whose rebuild already blew
    /// the flusher's compaction budget: that failure cannot heal by
    /// retrying (the `context` only grows), so re-selecting one would
    /// burn a budget's worth of CPU every tick forever. The flusher
    /// asks this every pass and compacts at most one candidate, so the
    /// policy stays amortized like the passages store's own (the next
    /// tick picks up the next-worst); the caller takes the heavy-ops
    /// permit before acting on the answer, which is why selection and
    /// compaction are separate steps rather than one method holding a
    /// permit it didn't need when the fleet is clean — the common
    /// case.
    pub fn auto_compact_candidate(&self, skip: &HashSet<String>) -> Option<(String, f64)> {
        let min_dead_ratio = self.0.auto_compact?;
        self.compaction_candidates(min_dead_ratio)
            .into_iter()
            .find(|(name, _)| !skip.contains(name))
    }

    /// Server-wide sweep: every `context` whose live dead ratio strictly
    /// exceeds `min_dead_ratio` is rebuilt via [`Self::compact_context`],
    /// worst ratio first, so a deadline that cuts the sweep short still
    /// recovers the most it could. Candidates come from
    /// [`Self::compaction_candidates`] — bookkeeping reads only.
    /// Sequential by design: the caller
    /// (`POST /maintenance/compact`) has already drained ordinary
    /// traffic before calling this, so there is no concurrency to hide
    /// behind parallelism, and one `context` at a time caps the sweep's
    /// peak memory at a single `context`'s footprint.
    pub fn run_maintenance_compaction(
        &self,
        min_dead_ratio: f64,
        deadline: Deadline,
    ) -> MaintenanceCompactionOutcome {
        let candidates = self.compaction_candidates(min_dead_ratio);
        let mut contexts = Vec::with_capacity(candidates.len());
        let mut skipped = Vec::new();
        let mut deadline_exceeded = false;
        for (id, _) in candidates {
            if deadline.expired() {
                deadline_exceeded = true;
                break;
            }
            // The response rows keep naming contexts by display name
            // (the wire's `name` value); the id addresses the rebuild.
            let name = self.name_of_stem(&id);
            match self.compact_context(&id, deadline) {
                Ok(outcome) => contexts.push(MaintenanceCompactionEntry { name, outcome }),
                Err(AccessError::DeadlineExceeded) => {
                    deadline_exceeded = true;
                    break;
                }
                Err(error) => {
                    // The message a plain client-facing string, not
                    // `{error:?}`: `skipped` is meant to be read by an
                    // operator off the sweep's own JSON response, not
                    // only found by grepping this warn line.
                    let message = match &error {
                        AccessError::NotFound => "no such context".to_string(),
                        AccessError::Load(message) => message.clone(),
                        AccessError::Unpersisted(message) => message.clone(),
                        AccessError::QuotaExceeded(message) => message.clone(),
                        // Handled above; unreachable here, kept for
                        // exhaustiveness against a future variant.
                        AccessError::DeadlineExceeded => "deadline exceeded".to_string(),
                    };
                    tracing::warn!(
                        context = %name,
                        ?error,
                        "maintenance sweep skipped a context"
                    );
                    skipped.push(MaintenanceCompactionSkip {
                        name,
                        error: message,
                    });
                }
            }
        }
        MaintenanceCompactionOutcome {
            contexts,
            deadline_exceeded,
            skipped,
        }
    }
}

/// [`AppState::compact_context`]'s "did the publish land" warning line,
/// or `None` when it did — pure, so the branch is unit-testable
/// without capturing `tracing` output (there is no dev-dependency in
/// this crate for that, and the log line is the ONLY observable effect
/// of the branch it lives in).
fn unpersisted_compact_warning(image_persisted: bool) -> Option<&'static str> {
    (!image_persisted).then_some(
        "compacted image could not be persisted to disk; the context keeps its previous \
         image — compact again once the disk recovers",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_proptest::{
        AliasInput, AssocInput, RetractionInput, config as proptest_config,
        json_roundtrip_f64_strategy, scenario_strategy,
    };
    use crate::registry::test_support::{assoc_op, plain, scratch_dir, stem_on_disk};
    use proptest::prelude::*;

    /// The three revision counters move on exactly their own lane —
    /// graph writes, passage writes, config changes — and read-only
    /// traffic and no-op updates move none of them (#149).
    #[test]
    fn revision_counts_each_lane_independently_and_ignores_reads() {
        let dir = scratch_dir("revision-lanes");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap(),
            ContextRevision::default(),
            "a fresh context starts at zeros"
        );

        state
            .add_associations(
                &state.id_of("sake"),
                vec![
                    assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("a.md")),
                    assoc_op("蔵", "創業", "1832", 1.0, Some("a.md")),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let after_graph = state.context_revision(&state.id_of("sake")).unwrap();
        assert_eq!(after_graph.graph, 2, "one bump per applied op");
        assert_eq!((after_graph.passages, after_graph.config), (0, 0));

        let mut passages = BTreeMap::new();
        passages.insert(
            "a.md".to_string(),
            crate::passages::PassageSubmission::plain("蔵は1832年創業。"),
        );
        state
            .store_passages(&state.id_of("sake"), passages)
            .unwrap()
            .unwrap();
        let after_passage = state.context_revision(&state.id_of("sake")).unwrap();
        assert_eq!(after_passage.passages, 1, "the passage log watermark");
        assert_eq!(
            after_passage.graph, 2,
            "a passage write moves no other lane"
        );

        state
            .update_meta(&state.id_of("sake"), None, None, None, Some(0.5))
            .unwrap()
            .unwrap();
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap().config,
            1,
            "a metadata change bumps config"
        );
        state
            .update_meta(&state.id_of("sake"), None, None, None, Some(0.5))
            .unwrap()
            .unwrap();
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap().config,
            1,
            "the same floor again changed nothing, so it bumps nothing"
        );

        state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .unwrap();
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap(),
            ContextRevision {
                graph: 2,
                passages: 1,
                config: 1
            },
            "reads move nothing"
        );

        // One retraction is a graph op AND a passage-log record: both
        // data lanes move, config stays.
        state.retract_source(&state.id_of("sake"), "a.md").unwrap();
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap(),
            ContextRevision {
                graph: 3,
                passages: 2,
                config: 1
            }
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// The guarantee ladder in [`ContextRevision`]'s doc: a clean
    /// restart serves the exact counters while still cold, a crashed
    /// one serves the sidecar's lagging value until the first load
    /// catches each data lane up against its own log (#149).
    #[test]
    fn revision_is_stable_across_a_clean_restart_and_catches_up_after_a_crashed_one() {
        let dir = scratch_dir("revision-restart");
        let clean = {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("a.md"))],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            let mut passages = BTreeMap::new();
            passages.insert(
                "a.md".to_string(),
                crate::passages::PassageSubmission::plain("高瀬が杜氏。"),
            );
            state
                .store_passages(&state.id_of("sake"), passages)
                .unwrap()
                .unwrap();
            state
                .update_meta(&state.id_of("sake"), None, None, None, Some(0.4))
                .unwrap()
                .unwrap();
            // The graceful-shutdown pair: the final flush, then the sweep.
            state.flush_dirty();
            state.persist_usage();
            state.context_revision(&state.id_of("sake")).unwrap()
        };

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let entry = state.directory_entry("sake").unwrap();
        assert!(!entry.loaded, "the directory answer must not load anything");
        assert_eq!(entry.revision, clean, "clean restart: exact, while cold");

        // More writes on both data lanes, then a crash: no flush, no sweep.
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "創業", "1832", 1.0, Some("b.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "b.md".to_string(),
            crate::passages::PassageSubmission::plain("創業は1832年。"),
        );
        state
            .store_passages(&state.id_of("sake"), passages)
            .unwrap()
            .unwrap();
        let live = state.context_revision(&state.id_of("sake")).unwrap();
        assert_eq!(live.graph, clean.graph + 1);
        assert_eq!(live.passages, clean.passages + 1);
        drop(state);

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap(),
            clean,
            "cold after a crash: the sidecar's lagging values"
        );
        // A graph load replays the WAL and floors the counter with its top.
        state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .unwrap();
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap().graph,
            live.graph
        );
        // A passage-store load replays its own log the same way.
        state
            .lookup_passages(&state.id_of("sake"), &["a.md".to_string()])
            .unwrap()
            .unwrap();
        assert_eq!(
            state
                .context_revision(&state.id_of("sake"))
                .unwrap()
                .passages,
            live.passages,
            "every search path loads before computing, so a cache fill never keys on the stale seed"
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// With the WAL disabled `wal_seq` never moves — the revision has
    /// its own counter precisely so that configuration still reports
    /// changes, and a reload of the (empty) log must not walk it back
    /// (#149).
    #[test]
    fn wal_off_writes_still_advance_the_graph_revision() {
        let dir = scratch_dir("revision-wal-off");
        let wal_off = || BootOptions {
            wal_enabled: false,
            ..BootOptions::default()
        };
        {
            let state = AppState::boot_with(dir.clone(), usize::MAX, None, wal_off()).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            assert_eq!(
                state.context_revision(&state.id_of("sake")).unwrap().graph,
                1
            );
            state.flush_dirty();
        }
        let state = AppState::boot_with(dir.clone(), usize::MAX, None, wal_off()).unwrap();
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap().graph,
            1,
            "flushed WAL-off writes keep their count across a restart"
        );
        state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .unwrap();
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap().graph,
            1,
            "the stale replay top (there is no log) must not regress the counter"
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// A rename carries the counters (same content, new name); a
    /// delete-recreate restarts them — the lineage reset callers must
    /// treat as invalidation (#149).
    #[test]
    fn revision_rides_a_rename_and_resets_on_recreate() {
        let dir = scratch_dir("revision-rename");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let before = state.context_revision(&state.id_of("sake")).unwrap();
        state
            .rename_context(&state.id_of("sake"), "brewery")
            .unwrap();
        assert_eq!(
            state.context_revision(&state.id_of("brewery")).unwrap(),
            before,
            "a rename is the same content under a new name"
        );
        state.delete(&state.id_of("brewery")).unwrap().unwrap();
        state.create("brewery", ContextMeta::default()).unwrap();
        assert_eq!(
            state.context_revision(&state.id_of("brewery")).unwrap(),
            ContextRevision::default(),
            "a recreate is a new lineage"
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// `export_context`'s hot path (#585): a repeatedly-failing export
    /// against an already-resident `context` must not keep bumping its
    /// LRU recency OR run a budget sweep, exactly as the doc above the
    /// `Slot::Hot` arm and the slow path's own comment both promise.
    /// Regression for the gap where only the slow (cold-load) path
    /// actually honored it.
    ///
    /// `enforce_budget`'s own skip (`if name == except { continue; }`)
    /// means the exported `context` is NEVER a candidate for its own
    /// call — watching "sake" stay resident would pass whether or not
    /// `enforce_budget("sake")` actually ran, so it cannot witness the
    /// skip. `budget_ops` is the one counter every `enforce_budget`
    /// call bumps before its cheap gate even runs (`engine.rs`), so it
    /// is checked directly instead.
    #[test]
    fn export_context_hot_path_skips_touch_and_enforce_budget_on_failure() {
        let dir = scratch_dir("export-hot-failure");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, None)],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("sake").unwrap();
        assert!(
            matches!(entry.inner.read().slot, Slot::Hot(_)),
            "must exercise the hot path, not the cold-load one"
        );
        let before_touch = entry.last_touch.load(Ordering::Relaxed);
        let before_budget_ops = state.0.budget_ops.load(Ordering::Relaxed);

        let already_expired = Deadline::after(std::time::Duration::ZERO);
        match state.export_context(&state.id_of("sake"), already_expired) {
            Err(AccessError::DeadlineExceeded) => {}
            other => panic!("expected DeadlineExceeded, got {}", other.is_ok()),
        }
        assert_eq!(
            entry.last_touch.load(Ordering::Relaxed),
            before_touch,
            "a failed hot-path export must not touch the entry"
        );
        assert_eq!(
            state.0.budget_ops.load(Ordering::Relaxed),
            before_budget_ops,
            "a failed hot-path export must not call enforce_budget either"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// `compact_passages_if_worthwhile` (taguru-code's sync, issue #452)
    /// has never had a single test in this repository despite four
    /// early-return branches — issue #587. A replica's snapshot and log
    /// are manifest-owned, so it must decline before ever touching the
    /// entry's passage store.
    #[test]
    fn compact_passages_if_worthwhile_never_compacts_on_a_replica() {
        let dir = scratch_dir("compact-worthwhile-replica");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            state
                .store_passages(
                    &state.id_of("sake"),
                    plain(BTreeMap::from([(
                        "a.md".to_string(),
                        "蔵は1832年創業。".to_string(),
                    )])),
                )
                .unwrap()
                .unwrap();
        }
        let wal_path = passages_wal_path(&dir, &stem_on_disk(&dir, "sake"));
        let before = fs::metadata(&wal_path).unwrap().len();
        assert!(before > 0, "sanity: the store has a pending log");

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

        assert!(
            !state.compact_passages_if_worthwhile("sake", 0),
            "a replica must decline even with a floor of zero"
        );
        assert_eq!(
            fs::metadata(&wal_path).unwrap().len(),
            before,
            "a declined replica compaction must leave the log untouched"
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// An unknown `context` name is the second early return.
    #[test]
    fn compact_passages_if_worthwhile_declines_an_unknown_context() {
        let dir = scratch_dir("compact-worthwhile-unknown");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert!(!state.compact_passages_if_worthwhile("no-such-context", 0));
        let _ = fs::remove_dir_all(dir);
    }

    /// A deleted (tombstoned) `context` is the third early return —
    /// `read_unless_deleted` must refuse it just as it does every other
    /// entry point.
    #[test]
    fn compact_passages_if_worthwhile_declines_a_deleted_context() {
        let dir = scratch_dir("compact-worthwhile-deleted");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        // Simulates the race `delete()` can open: still a member of the
        // registry map (so `lookup` finds it, exercising the
        // `read_unless_deleted()` branch rather than `lookup`'s own
        // `None` one) but its slot already flipped to the tombstone —
        // same shape as `run_maintenance_compaction_skips_a_deleted_entry_without_panicking`
        // above.
        let entry = state.lookup_named("sake").expect("just created");
        entry.inner.write().slot = Slot::Deleted;
        assert!(!state.compact_passages_if_worthwhile("sake", 0));
        let _ = fs::remove_dir_all(dir);
    }

    /// The watermark guard: a `context` whose passage log has never
    /// received a single write must not get store files minted just to
    /// compact nothing.
    #[test]
    fn compact_passages_if_worthwhile_declines_a_context_with_no_passage_history() {
        let dir = scratch_dir("compact-worthwhile-watermark-zero");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();

        assert!(!state.compact_passages_if_worthwhile("sake", 0));
        assert!(
            !passages_path(&dir, &state.stem_of("sake").unwrap()).exists(),
            "a declined compaction on an empty store must write nothing"
        );
        assert!(
            !passages_wal_path(&dir, &state.stem_of("sake").unwrap()).exists(),
            "a store that was never written to must never be touched on disk"
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// The one path where `compact_passages_if_worthwhile` actually
    /// runs: passage history past the floor folds the log into the
    /// snapshot, same as the write-path trigger it stands in for.
    #[test]
    fn compact_passages_if_worthwhile_compacts_past_the_floor() {
        let dir = scratch_dir("compact-worthwhile-runs");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        state
            .store_passages(
                &state.id_of("sake"),
                plain(BTreeMap::from([(
                    "a.md".to_string(),
                    "蔵は1832年創業。".to_string(),
                )])),
            )
            .unwrap()
            .unwrap();

        let wal_path = passages_wal_path(&dir, &state.stem_of("sake").unwrap());
        let pending = fs::metadata(&wal_path).unwrap().len();
        assert!(pending > 0, "sanity: the store has a pending log");

        assert!(
            state.compact_passages_if_worthwhile("sake", pending - 1),
            "a log past the floor is worthwhile to fold"
        );
        assert_eq!(
            fs::metadata(&wal_path).unwrap().len(),
            0,
            "the covered log truncates once compacted"
        );

        // An emptied log alone doesn't prove the passage survived —
        // an implementation that truncates the WAL before the snapshot
        // actually lands would pass the assertion above while losing
        // the write. Restart from disk and dereference it back.
        drop(state);
        let reopened = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let (passages, missing, _) = reopened
            .lookup_passages(&reopened.id_of("sake"), &["a.md".to_string()])
            .unwrap()
            .unwrap();
        assert!(missing.is_empty(), "{missing:?}");
        assert_eq!(
            passages.get("a.md").map(String::as_str),
            Some("蔵は1832年創業。")
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// Compaction sheds the dead weight retraction leaves behind,
    /// preserves every live fact, keeps the WAL watermark monotonic —
    /// a write after the compact replays correctly across a hard crash
    /// — and the shrunken image is what a restart boots.
    #[test]
    fn compaction_shrinks_the_image_and_stays_crash_safe() {
        let dir = scratch_dir("compact");
        let live_facts = |state: &AppState| -> Vec<(String, String, String, u64)> {
            let mut facts = state
                .read_context(&state.id_of("sake"), |context| {
                    context
                        .query_any(&[], &[], &[])
                        .into_iter()
                        .filter(|association| association.count > 0)
                        .map(|association| {
                            (
                                association.subject,
                                association.label,
                                association.object,
                                association.count,
                            )
                        })
                        .collect::<Vec<_>>()
                })
                .map_err(|_| "read")
                .unwrap();
            facts.sort();
            facts
        };
        let before;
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
                        assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                        assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md")),
                        assoc_op("蔵", "廃止銘柄", "旧銘", 1.0, Some("gone.md")),
                    ],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state
                .retract_source(&state.id_of("sake"), "gone.md")
                .unwrap();
            before = live_facts(&state);

            let outcome = state
                .compact_context(&state.id_of("sake"), Deadline::unbounded())
                .unwrap();
            assert!(
                outcome.bytes_after < outcome.bytes_before,
                "{outcome:?} must shrink"
            );
            assert_eq!(outcome.dead_edges, 1, "{outcome:?}");
            assert!(
                outcome.image_persisted,
                "an ordinary compact must publish its rebuilt image: {outcome:?}"
            );
            assert_eq!(live_facts(&state), before, "live content must survive");

            // A write AFTER the compact must replay across a crash —
            // the fresh image carries the old watermark, so the WAL
            // sequence keeps counting from where it was.
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("蔵", "創業年", "1907年", 1.0, Some("keep.md"))],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            // Drop WITHOUT flushing: the crash.
        }
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let after = live_facts(&state);
        assert_eq!(after.len(), before.len() + 1, "{after:?}");
        assert!(
            after
                .iter()
                .any(|(_, label, object, _)| label == "創業年" && object == "1907年"),
            "the post-compact write must replay: {after:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// #586, as compaction publishes under its lock: when the rebuilt
    /// image cannot be written (a full disk being the realistic cause),
    /// the call still answers with the rebuild's numbers but
    /// `image_persisted: false`, and the `context` keeps its previous
    /// image — in memory too, so no write is ever validated against a
    /// graph the disk does not hold. Compacting again once the disk
    /// recovers applies it.
    #[test]
    fn compact_context_keeps_the_previous_image_when_the_rebuild_cannot_publish() {
        let dir = scratch_dir("compact-unpersisted");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![
                    assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                    assoc_op("蔵", "廃止銘柄", "旧銘", 1.0, Some("gone.md")),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .retract_source(&state.id_of("sake"), "gone.md")
            .unwrap();
        let footprint = |state: &AppState| {
            state
                .read_context(&state.id_of("sake"), |context| context.footprint())
                .map_err(|_| "read")
                .unwrap()
        };
        let before = footprint(&state);

        // The rebuild itself does no persistence I/O; the publish's
        // sidecar write is the first op. Failing op #0 lands on it.
        fail_persistence_ops_after(0);
        let outcome = state
            .compact_context(&state.id_of("sake"), Deadline::unbounded())
            .expect("the call answers even though its publish failed");
        assert!(
            !clear_persistence_fault(),
            "the publish must be what failed"
        );
        assert!(
            outcome.bytes_after < outcome.bytes_before,
            "the numbers describe the rebuild: {outcome:?}"
        );
        assert!(!outcome.image_persisted, "{outcome:?}");
        assert_eq!(footprint(&state), before, "the previous image stays");

        let retried = state
            .compact_context(&state.id_of("sake"), Deadline::unbounded())
            .unwrap();
        assert!(retried.image_persisted, "{retried:?}");
        assert_eq!(retried.dead_edges, 1, "{retried:?}");
        assert!(footprint(&state) < before);

        let _ = fs::remove_dir_all(&dir);
    }

    /// The realistic full-disk shape: the publish's small sidecar lands
    /// and its big image does not. The sidecar must not keep the
    /// compacted graph's account — a cold read trusts it, and its
    /// near-zero dead weight would drop the context from every
    /// compaction sweep.
    #[test]
    fn a_compaction_whose_image_fails_after_its_sidecar_restores_the_sidecar() {
        let dir = scratch_dir("compact-sidecar-restore");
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
                        assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                        assoc_op("蔵", "廃止銘柄", "旧銘", 1.0, Some("gone.md")),
                    ],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state
                .retract_source(&state.id_of("sake"), "gone.md")
                .unwrap();
            state.flush_dirty();

            // Ops: sidecar stage (0), sidecar commit (1), image stage
            // (2) — fail the image, after the sidecar has landed.
            fail_persistence_ops_after(2);
            let outcome = state
                .compact_context(&state.id_of("sake"), Deadline::unbounded())
                .unwrap();
            assert!(!clear_persistence_fault(), "the image stage must fail");
            assert!(!outcome.image_persisted, "{outcome:?}");
        }
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let row = state.directory_entry("sake").unwrap();
        assert!(!row.loaded, "the row must come from the sidecar");
        assert_eq!(row.stats.dead_edges, 1, "{:?}", row.stats);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A write admitted right after a compaction whose publish failed
    /// must replay, after a crash, to what the live write did. Here
    /// the rebuild would drop the alias `X → C` (its canonical has no
    /// live edge): had the unpublished compacted graph stayed live,
    /// the write would make `X` a concept of its own while the replay
    /// over the old image resolves `X` to `C`.
    #[test]
    fn a_write_after_an_unpublished_compaction_replays_as_it_applied() {
        let dir = scratch_dir("compact-replay");
        let subjects = |state: &AppState| -> Vec<String> {
            let mut subjects: Vec<String> = state
                .read_context(&state.id_of("sake"), |context| {
                    context
                        .query_any(&[], &[], &[])
                        .into_iter()
                        .filter(|association| association.count > 0)
                        .map(|association| association.subject)
                        .collect()
                })
                .map_err(|_| "read")
                .unwrap();
            subjects.sort();
            subjects
        };
        let live;
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            let id = state.id_of("sake");
            state
                .add_associations(
                    &id,
                    vec![assoc_op("C", "旧", "Y", 1.0, Some("gone.md"))],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state
                .add_aliases(
                    &id,
                    &BTreeMap::from([("X".to_string(), "C".to_string())]),
                    &BTreeMap::new(),
                )
                .unwrap()
                .unwrap();
            state.flush_dirty();
            state.retract_source(&id, "gone.md").unwrap();
            fail_persistence_ops_after(0);
            let outcome = state.compact_context(&id, Deadline::unbounded()).unwrap();
            assert!(!clear_persistence_fault(), "the publish must have failed");
            assert!(!outcome.image_persisted, "{outcome:?}");
            state
                .add_associations(
                    &id,
                    vec![assoc_op("X", "新", "Z", 1.0, Some("new.md"))],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            live = subjects(&state);
            // Drop WITHOUT flushing: the crash.
        }
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert_eq!(
            subjects(&state),
            live,
            "the replay must match the live write"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The other publish failure: the compacted image's rename LANDED
    /// and only its directory fsync failed, so the disk now holds the
    /// compacted image. One synchronous retry of the fsync settles a
    /// transient failure: the publish is durable after all.
    #[test]
    fn a_compaction_whose_publish_fsync_fails_once_is_durable_after_the_retry() {
        use crate::storage::{clear_publish_sync_fault, fail_publish_syncs_after};
        let dir = scratch_dir("compact-unsynced-retry");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();
        state
            .add_associations(
                &id,
                vec![assoc_op("C", "旧", "Y", 1.0, Some("gone.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state.retract_source(&id, "gone.md").unwrap();
        // Publishes: sidecar (0), image (1) — the image's fsync fails once.
        fail_publish_syncs_after(1);
        let outcome = state.compact_context(&id, Deadline::unbounded()).unwrap();
        assert!(
            !clear_publish_sync_fault(),
            "the image's sync must have failed"
        );
        assert!(
            outcome.image_persisted,
            "the retry made it durable: {outcome:?}"
        );
        assert!(!state.lookup_id(&id).unwrap().dirty.load(Ordering::Relaxed));
        state
            .add_associations(
                &id,
                vec![assoc_op("X", "新", "Z", 1.0, Some("new.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    /// The fsync keeps failing: memory swaps to the compacted image the
    /// disk now holds (the alias `X → C` the rebuild drops would
    /// otherwise resolve live but not on replay), the call reports
    /// `image_persisted: false`, and writes are refused until a flush
    /// re-publishes the image durably — none is validated against a
    /// graph a power loss could drop. After that flush, a write applies
    /// and replays the same.
    #[test]
    fn a_compaction_whose_publish_fsync_keeps_failing_refuses_writes_until_durable() {
        use crate::storage::{clear_publish_sync_fault, fail_publish_syncs};
        let dir = scratch_dir("compact-unsynced-fenced");
        let subjects = |state: &AppState| -> Vec<String> {
            let mut subjects: Vec<String> = state
                .read_context(&state.id_of("sake"), |context| {
                    context
                        .query_any(&[], &[], &[])
                        .into_iter()
                        .filter(|association| association.count > 0)
                        .map(|association| association.subject)
                        .collect()
                })
                .map_err(|_| "read")
                .unwrap();
            subjects.sort();
            subjects
        };
        let write_x = |state: &AppState, id: &str| {
            state.add_associations(
                id,
                vec![assoc_op("X", "新", "Z", 1.0, Some("new.md"))],
                Deadline::unbounded(),
            )
        };
        let live;
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            let id = state.create("sake", ContextMeta::default()).unwrap();
            state
                .add_associations(
                    &id,
                    vec![assoc_op("C", "旧", "Y", 1.0, Some("gone.md"))],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state
                .add_aliases(
                    &id,
                    &BTreeMap::from([("X".to_string(), "C".to_string())]),
                    &BTreeMap::new(),
                )
                .unwrap()
                .unwrap();
            state.flush_dirty();
            state.retract_source(&id, "gone.md").unwrap();
            // Publishes: sidecar (0), then the image's sync AND its
            // retry fail.
            fail_publish_syncs(1, 2);
            let outcome = state.compact_context(&id, Deadline::unbounded()).unwrap();
            assert!(!clear_publish_sync_fault(), "both syncs must have failed");
            assert!(!outcome.image_persisted, "{outcome:?}");
            assert_eq!(outcome.aliases_dropped, 1, "{outcome:?}");
            assert!(state.lookup_id(&id).unwrap().dirty.load(Ordering::Relaxed));
            assert!(
                matches!(write_x(&state, &id), Err(AccessError::Unpersisted(_))),
                "no write may land on a graph the disk may not keep"
            );
            assert_eq!(state.flush_dirty(), vec!["sake".to_string()]);
            write_x(&state, &id).unwrap().unwrap();
            live = subjects(&state);
            assert_eq!(
                live,
                vec!["X".to_string()],
                "the write applies against the published (alias-free) graph"
            );
            // Drop WITHOUT flushing: the crash.
        }
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert_eq!(
            subjects(&state),
            live,
            "the replay must match the live write"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The warning line's own existence check, isolated from
    /// `compact_context`: fires only on `false`, never on `true`.
    #[test]
    fn unpersisted_compact_warning_only_fires_when_the_image_did_not_land() {
        assert_eq!(unpersisted_compact_warning(true), None);
        assert!(unpersisted_compact_warning(false).is_some());
    }

    fn apply_generated_context(
        state: &AppState,
        assoc_ops: &[AssocInput],
        alias_ops: &[AliasInput],
        retractions: &[RetractionInput],
    ) {
        let ops = assoc_ops
            .iter()
            .map(|op| AssocOp {
                subject: op.subject.to_string(),
                label: op.label.to_string(),
                object: op.object.to_string(),
                weight: op.weight,
                source: op.source.map(str::to_string),
                paragraph: op.paragraph,
            })
            .collect();
        state
            .add_associations(&state.id_of("generated"), ops, Deadline::unbounded())
            .unwrap()
            .unwrap();

        for alias_op in alias_ops {
            let (concepts, labels) = match alias_op {
                AliasInput::Concept { alias, canonical } => (
                    BTreeMap::from([(alias.to_string(), canonical.to_string())]),
                    BTreeMap::new(),
                ),
                AliasInput::Label { alias, canonical } => (
                    BTreeMap::new(),
                    BTreeMap::from([(alias.to_string(), canonical.to_string())]),
                ),
            };
            let _ = state
                .add_aliases(&state.id_of("generated"), &concepts, &labels)
                .unwrap();
        }

        for retraction in retractions {
            match retraction {
                RetractionInput::Source(source) => {
                    state
                        .retract_source(&state.id_of("generated"), source)
                        .unwrap();
                }
                RetractionInput::Association {
                    subject,
                    label,
                    object,
                } => {
                    state
                        .retract_association(&state.id_of("generated"), subject, label, object)
                        .unwrap();
                }
            }
        }
    }

    proptest! {
        #![proptest_config(proptest_config())]

        /// The operator path installs the same canonical `context` as the
        /// library rebuild, flushes it immediately, and re-applies state
        /// that lives outside the graph image when it is loaded again.
        #[test]
        fn registry_compaction_flushes_and_reloads_the_canonical_image(
            (assoc_ops, alias_ops, retractions) in scenario_strategy(),
            dice_floor in prop::option::of(json_roundtrip_f64_strategy(-1.0f64..2.0)),
        ) {
            let dir = scratch_dir("compact-property");
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create(
                    "generated",
                    ContextMeta {
                        dice_floor,
                        ..ContextMeta::default()
                    },
                )
                .unwrap();
            apply_generated_context(&state, &assoc_ops, &alias_ops, &retractions);
            // Project the current WAL watermark into the source image first;
            // compaction must carry this known non-zero value forward.
            prop_assert_eq!(state.flush_dirty(), vec!["generated"]);

            let (expected_image, expected_seq, expected_floor, expected_stats) = state
                .read_context(&state.id_of("generated"), |context| {
                    let (mut canonical, stats) =
                        context.compacted(Deadline::unbounded()).unwrap();
                    canonical.set_applied_seq(context.applied_seq());
                    canonical.set_dice_floor(Some(context.dice_floor()));
                    (
                        canonical.to_bytes(),
                        context.applied_seq(),
                        context.dice_floor(),
                        stats,
                    )
                })
                .unwrap();

            let outcome = state
                .compact_context(&state.id_of("generated"), Deadline::unbounded())
                .unwrap();
            prop_assert_eq!(outcome.dead_edges, expected_stats.dead_edges);
            prop_assert_eq!(outcome.aliases_dropped, expected_stats.aliases_dropped);
            state
                .read_context(&state.id_of("generated"), |context| {
                    assert_eq!(context.to_bytes(), expected_image);
                    assert_eq!(context.applied_seq(), expected_seq);
                    assert_eq!(context.dice_floor(), expected_floor);
                })
                .unwrap();
            let disk_image = fs::read(image_path(&dir, &state.stem_of("generated").unwrap())).unwrap();
            prop_assert_eq!(&disk_image, &expected_image);

            let second = state
                .compact_context(&state.id_of("generated"), Deadline::unbounded())
                .unwrap();
            prop_assert_eq!(second.dead_edges, 0);
            prop_assert_eq!(second.aliases_dropped, 0);
            drop(state);

            let reloaded = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            reloaded
                .read_context(&reloaded.id_of("generated"), |context| {
                    assert_eq!(context.to_bytes(), expected_image);
                    assert_eq!(context.applied_seq(), expected_seq);
                    assert_eq!(context.dice_floor(), expected_floor);
                })
                .unwrap();
            drop(reloaded);
            let _ = fs::remove_dir_all(dir);
        }

    }

    /// [`AppState::run_maintenance_compaction`] selects worst-ratio-first
    /// and drops anything at or under the floor — the ordering and the
    /// threshold `POST /maintenance/compact` promises callers.
    #[test]
    fn run_maintenance_compaction_orders_worst_ratio_first_and_applies_the_floor() {
        let dir = scratch_dir("maint-order");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

        state
            .create("clean", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("clean"),
                vec![
                    assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                    assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md")),
                    assoc_op("蔵", "産地", "灘", 1.0, Some("keep.md")),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        state
            .create("mild", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("mild"),
                vec![
                    assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                    assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md")),
                    assoc_op("蔵", "産地", "灘", 1.0, Some("keep.md")),
                    assoc_op("蔵", "廃止銘柄", "旧銘", 1.0, Some("gone.md")),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .retract_source(&state.id_of("mild"), "gone.md")
            .unwrap();

        state
            .create("rotten", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("rotten"),
                vec![
                    assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                    assoc_op("蔵", "廃止銘柄", "旧銘", 1.0, Some("gone.md")),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .retract_source(&state.id_of("rotten"), "gone.md")
            .unwrap();

        let outcome = state.run_maintenance_compaction(0.0, Deadline::unbounded());
        assert!(!outcome.deadline_exceeded);
        let names: Vec<&str> = outcome
            .contexts
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, vec!["rotten", "mild"], "{names:?}");
        assert_eq!(outcome.contexts[0].outcome.dead_edges, 1);
        assert_eq!(outcome.contexts[1].outcome.dead_edges, 1);

        let _ = fs::remove_dir_all(dir);
    }

    /// A cold `context`'s dead ratio comes from its persisted stats
    /// snapshot, not a load — [`AppState::run_maintenance_compaction`]'s
    /// whole point is picking candidates without paying for residency.
    #[test]
    fn run_maintenance_compaction_selects_a_cold_candidate_from_its_saved_stats() {
        let dir = scratch_dir("maint-cold");
        let state = AppState::boot(dir.clone(), 1, None).unwrap();

        state
            .create("rotten", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("rotten"),
                vec![
                    assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                    assoc_op("蔵", "廃止銘柄", "旧銘", 1.0, Some("gone.md")),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .retract_source(&state.id_of("rotten"), "gone.md")
            .unwrap();

        state
            .create("other", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // Touching "other" evicts "rotten" to cold under the one-byte budget.
        state
            .read_context(&state.id_of("other"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert!(
            !state.directory_entry("rotten").unwrap().loaded,
            "rotten must be cold before the sweep"
        );

        let outcome = state.run_maintenance_compaction(0.0, Deadline::unbounded());
        assert_eq!(outcome.contexts.len(), 1, "{outcome:?}");
        assert_eq!(outcome.contexts[0].name, "rotten");
        assert_eq!(outcome.contexts[0].outcome.dead_edges, 1);
        assert!(!outcome.deadline_exceeded);

        let _ = fs::remove_dir_all(dir);
    }

    /// [`AppState::auto_compact_candidate`] answers with the single
    /// worst `context` strictly past the trigger, ignores everything at
    /// or under it, steps to the next-worst when the worst is in the
    /// oversized skip set (without ever promoting anything from under
    /// the trigger), and — because compaction zeroes the winner's dead
    /// edges — finds nothing on the next ask: the amortized loop the
    /// flusher runs terminates by itself (issue #135).
    #[test]
    fn auto_compact_candidate_picks_the_worst_past_the_trigger_then_runs_dry() {
        let dir = scratch_dir("auto-candidate");
        // The deployment default: on, at DEFAULT_AUTO_COMPACT_RATIO.
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

        state
            .create("mild", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("mild"),
                vec![
                    assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                    assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md")),
                    assoc_op("蔵", "産地", "灘", 1.0, Some("keep.md")),
                    assoc_op("蔵", "廃止銘柄", "旧銘", 1.0, Some("gone.md")),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .retract_source(&state.id_of("mild"), "gone.md")
            .unwrap();

        state
            .create("semi", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("semi"),
                vec![
                    assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                    assoc_op("蔵", "銘柄", "青嶺", 1.0, Some("keep.md")),
                    assoc_op("蔵", "廃止銘柄", "旧銘", 1.0, Some("gone.md")),
                    assoc_op("蔵", "廃止蔵", "旧蔵", 1.0, Some("gone.md")),
                    assoc_op("蔵", "廃止杜氏", "旧氏", 1.0, Some("gone.md")),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .retract_source(&state.id_of("semi"), "gone.md")
            .unwrap();

        state
            .create("rotten", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("rotten"),
                vec![
                    assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                    assoc_op("蔵", "廃止銘柄", "旧銘", 1.0, Some("gone.md")),
                    assoc_op("蔵", "廃止蔵", "旧蔵", 1.0, Some("gone.md")),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .retract_source(&state.id_of("rotten"), "gone.md")
            .unwrap();

        // mild sits at 1/4 — under the 0.5 default; semi at 3/5,
        // rotten at 2/3: both qualify, worst first.
        let (candidate, ratio) = state
            .auto_compact_candidate(&HashSet::new())
            .expect("rotten is past the trigger");
        assert_eq!(candidate, state.id_of("rotten"), "candidates carry ids");
        assert!((ratio - 2.0 / 3.0).abs() < 1e-9, "{ratio}");

        // An oversized rebuild remembered by the flusher steps the
        // selection to the next-worst qualifier — the loop keeps
        // working around a context it cannot finish. The skip set
        // keys on ids too (rename-stable).
        let mut skip: HashSet<String> = [state.id_of("rotten")].into();
        let (candidate, ratio) = state
            .auto_compact_candidate(&skip)
            .expect("semi is the next-worst qualifier");
        assert_eq!(candidate, state.id_of("semi"));
        assert!((ratio - 3.0 / 5.0).abs() < 1e-9, "{ratio}");

        // Skipping every qualifier must not promote mild from under
        // the trigger.
        skip.insert(state.id_of("semi"));
        assert_eq!(state.auto_compact_candidate(&skip), None);

        state
            .compact_context(&state.id_of("rotten"), Deadline::unbounded())
            .unwrap();
        state
            .compact_context(&state.id_of("semi"), Deadline::unbounded())
            .unwrap();
        assert_eq!(
            state.auto_compact_candidate(&HashSet::new()),
            None,
            "the compacted winners must not re-trigger, and mild stays under"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// `auto_compact: None` (TAGURU_AUTO_COMPACT=0) is a hard off:
    /// selection answers nothing however rotten the fleet, so the
    /// flusher never takes a permit — or any lock — for the feature.
    #[test]
    fn auto_compact_candidate_is_none_while_the_feature_is_off() {
        let dir = scratch_dir("auto-off");
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            None,
            BootOptions {
                auto_compact: None,
                ..BootOptions::default()
            },
        )
        .unwrap();

        state
            .create("rotten", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("rotten"),
                vec![
                    assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                    assoc_op("蔵", "廃止銘柄", "旧銘", 1.0, Some("gone.md")),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .retract_source(&state.id_of("rotten"), "gone.md")
            .unwrap();

        assert_eq!(state.auto_compact_candidate(&HashSet::new()), None);

        let _ = fs::remove_dir_all(dir);
    }

    /// A `Slot::Deleted` entry observed inside the sweep (the tombstone
    /// left for anyone holding the entry's `Arc` from before a concurrent
    /// `delete`) is skipped, not treated as a crash or a candidate.
    #[test]
    fn run_maintenance_compaction_skips_a_deleted_entry_without_panicking() {
        let dir = scratch_dir("maint-deleted");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("ghost", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("ghost"),
                vec![assoc_op("蔵", "廃止銘柄", "旧銘", 1.0, Some("gone.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .retract_source(&state.id_of("ghost"), "gone.md")
            .unwrap();

        // Simulates the race `delete()` can open: still a member of the
        // registry map (so the sweep's snapshot picks it up) but its
        // slot already flipped to the tombstone, as if a concurrent
        // `delete()` had reached that half of its two-step teardown.
        let entry = state.lookup_named("ghost").expect("just created");
        entry.inner.write().slot = Slot::Deleted;

        let outcome = state.run_maintenance_compaction(0.0, Deadline::unbounded());
        assert!(outcome.contexts.is_empty(), "{outcome:?}");
        assert!(!outcome.deadline_exceeded);

        let _ = fs::remove_dir_all(dir);
    }

    /// #586: before this, a candidate the sweep selected but then
    /// failed to compact (a load failure here — a `Cold` entry whose
    /// on-disk image cannot be read) vanished from the response with
    /// nothing but a `warn!` line to explain it; `contexts: []` alone
    /// is indistinguishable from a fleet that had nothing left to
    /// compact. `skipped` must name it and carry the same message a
    /// caller of `compact_context` directly would have gotten.
    #[test]
    fn run_maintenance_compaction_reports_a_load_failure_as_a_skip_not_silence() {
        let dir = scratch_dir("maint-skip-load-failure");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![
                    assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("keep.md")),
                    assoc_op("蔵", "廃止銘柄", "旧銘", 1.0, Some("gone.md")),
                ],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .retract_source(&state.id_of("sake"), "gone.md")
            .unwrap();

        // Flush so the cached `inner.stats` snapshot `evict_entry`
        // caches on the way down actually reflects the retraction
        // (only a flush or an eviction refreshes it — a plain
        // `logged_write` like `retract_source` does not), then evict
        // for real: `compaction_candidates` reads that cached snapshot
        // for a `Cold` entry, and `ensure_hot` inside `compact_context`
        // will actually try to load it from disk rather than short-
        // circuiting on an already-hot slot.
        state.flush_dirty();
        let entry = state.lookup_named("sake").expect("just created");
        assert!(
            state.evict_entry("sake", &entry),
            "sanity: an unpinned context must evict cleanly"
        );

        // A directory where the image file should be: `ensure_hot`'s
        // `fs::read` fails without ever reaching the parser, the same
        // technique the rename/sweep tests elsewhere in this crate use
        // to force a deterministic, real (not injected) I/O failure.
        let image = image_path(&dir, &state.stem_of("sake").unwrap());
        fs::remove_file(&image).unwrap();
        fs::create_dir_all(&image).unwrap();

        let outcome = state.run_maintenance_compaction(0.0, Deadline::unbounded());
        assert!(
            outcome.contexts.is_empty(),
            "a candidate that failed outright must not appear as compacted: {outcome:?}"
        );
        assert!(!outcome.deadline_exceeded);
        assert_eq!(outcome.skipped.len(), 1, "{outcome:?}");
        assert_eq!(outcome.skipped[0].name, "sake");
        assert!(
            outcome.skipped[0].error.contains("image unreadable"),
            "{outcome:?}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn dirty_contexts_survive_flush_and_cold_boot() {
        let dir = scratch_dir("flush");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .write_context("sake", |context| {
                    context
                        .associate("青嶺酒造", "代表銘柄", "青嶺", 1.0)
                        .unwrap();
                })
                .map_err(|_| "write")
                .unwrap();
            state.flush_dirty();
        }

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        // Cold entries serve directory stats from the sidecar snapshot.
        let directory = state.directory();
        let sake = directory.iter().find(|e| e.name == "sake").unwrap();
        assert!(!sake.loaded);
        assert_eq!(sake.stats.associations, 1);

        let recalled = state
            .read_context(&state.id_of("sake"), |context| context.recall("青嶺").len())
            .map_err(|_| "reload")
            .unwrap();
        assert_eq!(recalled, 1);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn directory_page_seeks_by_name_with_a_cursor_independent_total() {
        let dir = scratch_dir("directory-page");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        for name in ["cherry", "apple", "banana"] {
            state.create(name, ContextMeta::default()).unwrap();
        }

        let (total, first) = state.directory_page(None, None, 2);
        assert_eq!(total, 3);
        let names: Vec<&str> = first.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["apple", "banana"]);

        let (total, second) = state.directory_page(Some("banana"), None, 2);
        assert_eq!(total, 3, "total stays constant across pages");
        let names: Vec<&str> = second.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["cherry"]);

        // Deleting a context drops it from the very next page.
        let apple = state.stem_of("apple").unwrap();
        state.delete(&apple).unwrap().unwrap();
        let (total, page) = state.directory_page(None, None, 10);
        assert_eq!(total, 2);
        let names: Vec<&str> = page.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["banana", "cherry"]);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn directory_page_skips_past_a_seek_window_tombstoned_before_describe() {
        let dir = scratch_dir("directory-page-tombstoned-window");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        for name in ["apple", "banana"] {
            state.create(name, ContextMeta::default()).unwrap();
        }

        // The race directory_page's doc comment describes: a handle
        // survives because the seek already cloned its Arc out of the
        // registry, but the slot it points at is tombstoned before
        // describe_entry reads it — the same effect AppState::delete
        // has on a handle the seek already cloned, without actually
        // removing "apple" from the BTreeMap so the seek still lands
        // on it.
        {
            let registry = state.0.registry.read();
            let entry = registry.unique("apple").unwrap();
            entry.inner.write().slot = Slot::Deleted;
        }

        // limit 1 makes the whole seek window ("apple" alone) lose the
        // race — a false end of directory would stop right here and
        // never see "banana".
        let (total, page) = state.directory_page(None, None, 1);
        assert_eq!(total, 2);
        let names: Vec<&str> = page.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["banana"]);

        let _ = fs::remove_dir_all(dir);
    }
}
