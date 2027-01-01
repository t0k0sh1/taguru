use super::*;
use std::time::Instant;

enum LoggedSeq {
    InMemory(u64),
    LastKnown(u64),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Incarnation(u64);

impl Incarnation {
    pub(super) fn created_now() -> Self {
        static CREATED: AtomicU64 = AtomicU64::new(0);
        Self(CREATED.fetch_add(1, Ordering::Relaxed) + 1)
    }

    pub(crate) fn is_of_a_context_created_since_the_start(self) -> bool {
        self != Self::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Registration {
    Registered(Incarnation),
    BeingDeleted,
    Unregistered,
}

/// The `context` was locked for as long as the caller could wait.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Busy;

impl Entry {
    fn newest_graph_seq(&self, deadline: Instant) -> Result<LoggedSeq, Busy> {
        let inner = self.inner.try_read_until(deadline).ok_or(Busy)?;
        let seq = inner.last_logged_seq();
        Ok(match inner.slot {
            Slot::Hot(_) => LoggedSeq::InMemory(seq),
            Slot::Cold | Slot::Deleted => LoggedSeq::LastKnown(seq),
        })
    }

    fn newest_passage_seq(&self, deadline: Instant) -> Result<LoggedSeq, Busy> {
        let store = self.passages.try_lock_until(deadline).ok_or(Busy)?.clone();
        Ok(match store {
            Some(store) => LoggedSeq::InMemory(store.watermark_unless_busy(deadline).ok_or(Busy)?),
            None => LoggedSeq::LastKnown(self.evicted_passage_seq.load(Ordering::Relaxed)),
        })
    }
}

impl AppState {
    /// Under `serve --replica`: the write-refusal's payload, and the
    /// flag every locally-derived persistence path checks.
    pub fn replica(&self) -> Option<&Arc<crate::replica::ReplicaInfo>> {
        self.0.replica.as_ref()
    }

    pub(super) fn record_unshipped_write(&self) -> io::Result<()> {
        self.0.unshipped_writes.record()
    }

    pub fn is_replica(&self) -> bool {
        self.0.replica.is_some()
    }

    /// [`AppState::name_of_stem`] for a caller that must not wait past
    /// `deadline` while the `context` is loaded or written.
    pub(crate) fn name_unless_busy(&self, stem: &str, deadline: Instant) -> Option<String> {
        let entry = self.lookup_id(stem)?;
        let inner = entry.inner.try_read_until(deadline)?;
        Some(inner.name.clone())
    }

    pub(crate) fn incarnation_of(&self, stem: &str) -> Incarnation {
        match self.registration_of(stem) {
            Registration::Registered(incarnation) => incarnation,
            Registration::BeingDeleted | Registration::Unregistered => Incarnation::default(),
        }
    }

    pub(crate) fn registration_of(&self, stem: &str) -> Registration {
        let registry = self.0.registry.read();
        match registry.get_id(stem) {
            Some(entry) => Registration::Registered(entry.incarnation),
            None if self.0.pending_deletes.lock().contains(stem) => Registration::BeingDeleted,
            None => Registration::Unregistered,
        }
    }

    /// The seq of the last record a client got an acknowledgement for,
    /// from the graph log or the passage log of `stem`. A log can end in
    /// a record whose write failed and is about to be rolled back, and a
    /// save empties it, so what `newest_in_log` says is only the answer
    /// while the `context` is not in memory.
    pub(crate) fn newest_acknowledged_seq(
        &self,
        stem: &str,
        of_passages: bool,
        newest_in_log: Option<u64>,
        deadline: Instant,
    ) -> Result<Option<u64>, Busy> {
        let Some(entry) = self.lookup_id(stem) else {
            return Ok(newest_in_log);
        };
        let known = if of_passages {
            entry.newest_passage_seq(deadline)?
        } else {
            entry.newest_graph_seq(deadline)?
        };
        Ok(match (known, newest_in_log) {
            (LoggedSeq::InMemory(seq), Some(in_log)) => Some(seq.min(in_log)),
            (LoggedSeq::LastKnown(_), Some(in_log)) => Some(in_log),
            (LoggedSeq::InMemory(seq) | LoggedSeq::LastKnown(seq), None) => {
                Some(seq).filter(|&seq| seq > 0)
            }
        })
    }

    /// Replica tailer: registers a `context` a newer manifest introduced
    /// — the runtime twin of boot's hydrator registration. Idempotent;
    /// the sidecar meta is already local (the shared hydration pass
    /// lands every meta before families are touched).
    /// Returns the display name the `context` registered (or was
    /// already registered) under — the tailer's log label — or `None`
    /// for a family the boot scan would refuse (a pre-id sidecar or
    /// stem, or a sidecar recording a foreign id): registering one
    /// would let a later local write stamp it with `id: <stem>`,
    /// laundering it into the current format, so the tailer treats the
    /// stem as failed instead. A replica cannot refuse its whole poll
    /// the way boot refuses a directory — it is already serving.
    ///
    /// An already-registered entry's name is read only after the
    /// registry guard is gone (the module's locking contract): the
    /// entry may be mid-load under its write lock, and parking on it
    /// while holding the registry would stall every lookup behind it.
    pub(crate) fn replica_register(&self, stem: &str) -> Option<String> {
        if let Some(entry) = self.lookup_id(stem) {
            return Some(entry.inner.read().name.clone());
        }
        let meta_file = match read_scanned_meta(&self.0.data_dir, stem) {
            ScannedMeta::Current(meta_file) | ScannedMeta::Degraded(meta_file) => meta_file,
            ScannedMeta::PreId => {
                tracing::warn!(
                    stem,
                    "tailed sidecar records no context id (pre-ADR 0045); the stem is \
                     not registered — the lineage needs an export → import migration"
                );
                return None;
            }
            ScannedMeta::NotAnId => {
                tracing::warn!(
                    stem,
                    "tailed family's stem is not a context id (pre-ADR 0045); the stem is \
                     not registered — the lineage needs an export → import migration"
                );
                return None;
            }
            ScannedMeta::ForeignId(id) => {
                tracing::warn!(
                    stem,
                    recorded_id = %id,
                    "tailed sidecar records another stem's id; the stem is not registered"
                );
                return None;
            }
        };
        // The name lives in the sidecar (ADR 0045); a writer of this
        // build always records it, so the fallback to the stem is the
        // same degraded-sidecar posture the boot scan takes.
        let name = meta_file.name.clone().unwrap_or_else(|| stem.to_string());
        let raced = {
            let mut registry = self.0.registry.write();
            match registry.get_id(stem) {
                Some(entry) => Some(Arc::clone(entry)),
                None => {
                    // Not schema-verified here, same asymmetry as
                    // boot's hydrator registration (`boot_with`): the
                    // family this digest describes is not necessarily
                    // local yet, only the meta is. `ensure_hot`'s own
                    // copy of ADR 0009 §5.2's check runs once a load
                    // actually needs the bytes.
                    let entry = Entry::cold_from_meta(
                        stem.to_string(),
                        name.clone(),
                        meta_file,
                        0,
                        0,
                        None,
                    );
                    entry.note_replaced_vectors();
                    registry.insert(&name, Arc::new(entry));
                    None
                }
            }
        };
        match raced {
            Some(entry) => Some(entry.inner.read().name.clone()),
            None => Some(name),
        }
    }

    pub(crate) fn replica_note_replaced_vectors(&self, stem: &str) {
        if let Some(entry) = self.lookup_id(stem) {
            entry.note_replaced_vectors();
        }
    }

    /// Replica tailer: the in-memory half of applying one tailed
    /// family — the files landed already (the hydrator's verified
    /// fetch); this re-reads the sidecar meta (pin flips, description
    /// and tuning edits arrive through the manifest like everything
    /// else), drops the loaded copy so the next read serves the new
    /// bytes through the ordinary load path (image plus watermark
    /// replay), and reloads immediately when pinned — pinned means
    /// resident, on a replica as anywhere.
    pub(crate) fn replica_refresh(&self, stem: &str) {
        let Some(entry) = self.lookup_id(stem) else {
            return;
        };
        if let Some(inner) = entry.lock_unless_deleted() {
            let sidecar = read_meta_file(&self.0.data_dir, stem);
            self.install_sidecar(&entry, inner, sidecar);
        }
        let Some(mut inner) = entry.lock_unless_deleted() else {
            return;
        };
        if inner.meta.pinned {
            let name = inner.name.clone();
            if let Err(error) = ensure_hot(
                &self.0.data_dir,
                &entry.id,
                &mut inner,
                &self.0.metrics,
                self.0.hydrator.as_deref(),
            ) {
                tracing::warn!(context = %name, %error, "pinned context not reloaded after tailing");
            }
            self.recount_entry(&mut inner);
        }
    }

    pub(crate) fn fill_in_the_background(&self, hydrator: &Arc<crate::hydrate::Hydrator>) {
        let (loader, taker) = (self.clone(), self.clone());
        hydrator.spawn_background_fill(
            move || loader.preload_pinned(),
            move |stem| taker.reread_moved_sidecar(stem),
        );
    }

    pub(crate) fn reread_moved_sidecar(&self, stem: &str) -> io::Result<()> {
        self.take_over_moved_sidecar(stem).inspect_err(|error| {
            tracing::warn!(
                stem,
                %error,
                "could not take over the newer sidecar of a context that moved while it was \
                 hydrated; the context stays refused until a retry succeeds"
            );
        })
    }

    fn take_over_moved_sidecar(&self, stem: &str) -> io::Result<()> {
        let (Some(entry), Some(hydrator)) = (self.lookup_id(stem), &self.0.hydrator) else {
            return Ok(());
        };
        if !hydrator.awaits_the_registry(stem) {
            return Ok(());
        }
        let install_file = hydrator.fetch_moved_sidecar(stem)?;
        let _serialized = entry.rename.lock();
        let Some(inner) = entry.lock_unless_deleted() else {
            return Ok(());
        };
        install_file()?;
        let sidecar = readable_meta_file(&self.0.data_dir, stem)?;
        hydrator.note_registry_caught_up(stem);
        self.install_sidecar(&entry, inner, sidecar);
        Ok(())
    }

    fn install_sidecar(
        &self,
        entry: &Entry,
        mut inner: parking_lot::RwLockWriteGuard<'_, EntryInner>,
        sidecar: MetaFile,
    ) {
        let stem = entry.id.as_str();
        let MetaFile {
            id: _,
            name: tailed_name,
            meta,
            stats,
            usage: _,
            revision,
            schema_digest,
        } = sidecar;
        // An upstream rename arrives as a meta change like any other
        // (the stem — the id — never moves): swap the display name and
        // re-index it below, once `inner` is released (registry after
        // entry lock would invert the crate's lock order).
        let renamed_from = tailed_rename(tailed_name, &inner.name)
            .map(|tailed_name| std::mem::replace(&mut inner.name, tailed_name));
        inner.meta = meta;
        inner.stats = stats;
        // Not `max`-merged like the revision counters below: a digest
        // is a content fingerprint, not a monotonic counter, so the
        // freshly re-read sidecar's value is simply the current truth
        // — same posture as `meta`/`stats` just above. `load_failure`
        // is cleared a few lines down regardless, so a stale digest
        // left over from a load that quarantined on the OLD value
        // cannot linger past this refresh either way.
        inner.schema_digest = schema_digest;
        // Dropped, not re-resolved inline: the digest may have just
        // changed and re-verifying against a schema file the shared
        // hydration pass has not necessarily re-fetched yet would risk
        // the exact stale-content-under-a-fresh-digest window ADR 0009
        // §5.2 exists to catch. `schema_of`/`ensure_hot`'s lazy
        // resolution re-checks the file against this fresh digest on
        // next read, same as any other cold entry.
        inner.schema = None;
        // Monotonic re-seed: the writer's sidecar lags its shipped WAL
        // by a flush interval, and this replica's own last load may
        // already have replayed past it — a tailed refresh must move
        // the counters forward, never walk them back.
        inner.graph_revision = inner.graph_revision.max(revision.graph);
        inner.published_graph_revision = inner.published_graph_revision.max(revision.graph);
        inner.config_revision = inner.config_revision.max(revision.config);
        entry
            .passage_revision
            .fetch_max(revision.passages, Ordering::Relaxed);
        // The monotonic re-seed is exactly why the retrieval cache
        // cannot key on revisions alone here: an upstream
        // delete+recreate arrives as this same in-place refresh, with
        // the counters pinned by the `max` while the content switches
        // lineage. A fresh identity makes every key minted against the
        // old bytes unreachable (see `EntryInner::cache_identity`).
        inner.invalidate_cache_identity();
        inner.load_failure = None;
        // Re-stat both WAL gauges: on a replica the bytes arrive as
        // tailed file copies, never through the writer's live
        // increments, and `ensure_hot`'s own re-stat runs only on the
        // next load (at once for a replica's pinned entry) — without
        // this, a cold unpinned context the tailer keeps growing
        // understates `taguru_wal_bytes` indefinitely.
        inner.wal_bytes = wal::restat_len(&wal_path(&self.0.data_dir, stem), inner.wal_bytes);
        inner.passages_wal_bytes = wal::restat_len(
            &passages_wal_path(&self.0.data_dir, stem),
            inner.passages_wal_bytes,
        );
        self.refresh_entry_disk_usage(&inner.name, entry);
        if matches!(inner.slot, Slot::Hot(_)) {
            inner.slot = Slot::Cold;
            // The same bump eviction does: a flush that staged this
            // entry's image must see the slot it captured is gone.
            // Vacuous on a replica (nothing flushes) — kept so this
            // function cannot silently rot if that ever changes.
            inner.image_generation += 1;
        }
        self.recount_entry(&mut inner);
        // Derived residents follow the graph copy out — dropped, never
        // persisted: their sidecars are the manifest's business.
        *entry.passages.lock() = None;
        *entry.bm25.write() = None;
        entry.bm25_dirty.store(false, Ordering::Relaxed);
        *entry.passage_vectors.lock() = None;
        *entry.vectors.lock() = None;
        *entry.passages_load_failure.lock() = None;
        *entry.passage_vectors_load_failure.lock() = None;
        *entry.vectors_load_failure.lock() = None;
        drop(inner);
        if let Some(renamed_from) = renamed_from {
            let renamed_to = entry.inner.read().name.clone();
            let mut registry = self.0.registry.write();
            let registered = registry.get_id(&entry.id);
            if registered.is_some_and(|registered| std::ptr::eq(&**registered, entry)) {
                registry.reindex(&entry.id, &renamed_from, &renamed_to);
            }
        }
    }

    /// Replica tailer: deregisters a `context` the lineage no longer
    /// carries. The in-memory teardown only — the files are the
    /// hydrator's business (its shared pass removes what the manifest
    /// does not know), and nothing here writes: no deletion marker, no
    /// `group` sweep (the manifest's own `group` files arrive already
    /// swept by the writer that deleted the `context`).
    /// Returns the dropped `context`'s display name (the tailer's log
    /// and metrics label), or `None` when the stem was not registered.
    /// The name is the index's own (`delete`'s posture): the entry
    /// lock is taken only after the registry guard is released.
    pub(crate) fn replica_deregister(&self, stem: &str) -> Option<String> {
        let (entry, name) = {
            let mut registry = self.0.registry.write();
            let name = registry.name_of(stem)?;
            (registry.remove_id(stem, &name)?, name)
        };
        let mut inner = entry.inner.write();
        self.tombstone_locked(&mut inner, &entry);
        Some(name)
    }

    /// Replica tailer: re-reads `group` records from disk after a shared
    /// refresh landed new `group` files. Read-only by design — no
    /// corrupt set-aside, no reconcile persistence: the
    /// manifest is the author here, and anything odd heals when the
    /// next diff refetches the file. A record that does not parse
    /// falls back to its previous in-memory version rather than
    /// vanishing mid-serve — except the first time this replica ever
    /// sees that `group`, when there IS no previous version: it simply
    /// stays absent until a later poll lands a parseable copy (see the
    /// `carried` loop's own comment).
    pub(crate) fn replica_reload_groups(&self) {
        let entries = match fs::read_dir(&self.0.data_dir) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(%error, "replica group reload could not list the data directory");
                return;
            }
        };
        let mut fresh: BTreeMap<String, groups::StoredGroup> = BTreeMap::new();
        let mut carried: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("group") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            // The boot scan's classification, read-only: a pre-id or
            // foreign-id file the writer would never have produced is
            // skipped (a writer refuses to boot on one), and only a
            // current record is ever served.
            let parsed = fs::read(&path).map(|bytes| groups::classify_group(stem, &bytes));
            match parsed {
                Ok(groups::ScannedGroup::Current(record)) => {
                    fresh.insert(record.id.clone(), record);
                }
                Ok(groups::ScannedGroup::PreId | groups::ScannedGroup::ForeignId(_)) => {
                    tracing::warn!(
                        group_id = %stem,
                        "tailed group file is not a current record for its stem; skipping it"
                    );
                }
                Ok(groups::ScannedGroup::Corrupt(error)) => {
                    // Whether a previous record exists is decided
                    // below, once every file is read — this line
                    // cannot yet promise "keeping its previous record".
                    tracing::warn!(group_id = %stem, %error, "tailed group file does not parse");
                    carried.push(stem.to_string());
                }
                Err(error) => {
                    tracing::warn!(group_id = %stem, %error, "tailed group file unreadable");
                    carried.push(stem.to_string());
                }
            }
        }
        let mut groups = self.0.groups.write();
        for id in carried {
            match groups.get(&id) {
                Some(previous) => {
                    fresh.insert(id, previous.clone());
                }
                None => {
                    // No fallback exists for a `group` this replica has
                    // never held a good copy of — it stays absent from
                    // `fresh` (not inserted, not repaired-around) until
                    // the manifest's next diff lands a parseable file.
                    tracing::warn!(
                        group_id = %id,
                        "no previous record to fall back to for this unreadable group; \
                         it stays absent until a later poll lands a parseable copy"
                    );
                }
            }
        }
        // `repair_nesting` requires dangling child references dropped
        // first (its own doc comment) — the other two callers
        // (`boot::reconcile_groups`, `inspect`'s shape preview) both do
        // this before calling it; a `group` `carried` above but with no
        // fallback (just warned about, immediately above) is exactly
        // the kind of dangling reference this guards against, since
        // some OTHER record's `group_ids` set may still name it.
        let scanned = fresh.clone();
        for record in fresh.values_mut() {
            record.group_ids.retain(|child| scanned.contains_key(child));
        }
        groups::repair_nesting(&mut fresh);
        *groups = groups::GroupTable::new(fresh);
    }
}

/// The rename a tailed sidecar carries, if any: the recorded display
/// name, when it differs from the current one. Pure and separate so
/// the equality that decides "this refresh is a rename" is pinned by
/// its own test — inside `replica_refresh` a wrongly-firing arm is
/// behaviorally invisible (replacing a name with itself and moving an
/// id between one set and the same set are both no-ops).
fn tailed_rename(tailed_name: Option<String>, current: &str) -> Option<String> {
    tailed_name.filter(|tailed_name| tailed_name != current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::test_support::{
        MockEmbeddings, assoc_op, boot_for_passage_embedding, plain,
        registry_free_while_entry_locked, scratch_dir, test_id,
    };
    use crate::ship::REPLICATION_RECORD;

    /// A tailed sidecar as a writer of this build lands it: the stem's
    /// own id, plus a display name and description.
    fn land_meta(dir: &Path, stem: &str, name: &str, description: &str) {
        fs::write(
            meta_path(dir, stem),
            format!(
                r#"{{"id":"{stem}","name":"{name}","description":"{description}","pinned":false}}"#
            ),
        )
        .unwrap();
    }

    #[test]
    fn the_newest_acknowledged_seq_outlives_the_log_and_the_eviction_that_emptied_it() {
        let dir = scratch_dir("newest-acknowledged");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();
        let now = Instant::now;
        let try_ask =
            |of_passages, in_log| state.newest_acknowledged_seq(&id, of_passages, in_log, now());
        let ask = |of_passages, in_log| try_ask(of_passages, in_log).unwrap();
        assert_eq!(ask(false, None), None);
        assert_eq!(ask(true, None), None);
        assert_eq!(ask(true, Some(7)), Some(7));

        let ops = vec![assoc_op("a", "b", "c", 1.0, None)];
        let written = state.add_associations(&id, ops, Deadline::unbounded());
        written.unwrap().unwrap();
        let passages = plain(BTreeMap::from([("note".to_string(), "text".to_string())]));
        state.store_passages(&id, passages).unwrap().unwrap();
        let annotated = state.annotate(&id, "note", None, "remark".to_string(), None);
        assert!(annotated.unwrap().is_ok());
        for (of_passages, newest) in [(false, 1), (true, 2)] {
            assert_eq!(ask(of_passages, None), Some(newest));
            assert_eq!(ask(of_passages, Some(9)), Some(newest));
            assert_eq!(ask(of_passages, Some(1)), Some(1));
        }

        let entry = state.lookup_id(&id).unwrap();
        assert!(state.evict_entry("sake", &entry));
        let log = fs::metadata(passages_wal_path(&dir, &id)).unwrap();
        assert_eq!(log.len(), 0);
        assert_eq!(ask(false, None), Some(1));
        assert_eq!(ask(true, None), Some(2));
        assert_eq!(ask(true, Some(9)), Some(9));

        assert_eq!(state.name_unless_busy(&id, now()).as_deref(), Some("sake"));
        let being_written = entry.inner.write();
        assert_eq!(state.name_unless_busy(&id, now()), None);
        assert_eq!(try_ask(false, Some(1)), Err(Busy));
        drop(being_written);
        let being_loaded = entry.passages.lock();
        assert_eq!(try_ask(true, Some(1)), Err(Busy));
        drop(being_loaded);
        let unknown = state.newest_acknowledged_seq("none", false, Some(3), now());
        assert_eq!(unknown, Ok(Some(3)));
        let _ = fs::remove_dir_all(dir);
    }

    /// The retrieval cache's guard against a replica lineage switch: a
    /// tailed refresh `max`es the revision counters (they must never
    /// walk backward), so an upstream delete+recreate can change a
    /// `context`'s content while every lane reads unchanged — the fresh
    /// `cache_identity` is what makes keys minted against the old
    /// bytes unreachable. Recreate-on-a-writer needs no such hand:
    /// delete tears the entry down and create builds a new one, which
    /// mints its own identity.
    #[test]
    fn a_replica_refresh_mints_a_fresh_cache_identity_under_unmoved_revisions() {
        let dir = scratch_dir("revision-remint");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        let key = |state: &AppState| {
            state
                .retrieval_key(
                    crate::metrics::RetrievalCacheOp::Recall,
                    std::slice::from_ref(&state.id_of("sake")),
                    Some("params".to_string()),
                )
                .expect("a live context keys")
        };
        let before = key(&state);
        state.replica_refresh(&state.stem_of("sake").unwrap());
        let after = key(&state);
        assert_eq!(
            before.targets[0].lanes, after.targets[0].lanes,
            "the refresh moved no revision lane"
        );
        assert_ne!(
            before.targets[0].identity, after.targets[0].identity,
            "the identity is re-minted, so the old key can never hit again"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_replica_refresh_reports_the_tailed_image_size() {
        let dir = scratch_dir("replica-refresh-image-bytes");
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
        state.create("sake", ContextMeta::default()).unwrap();
        let stem = state.stem_of("sake").unwrap();
        fs::write(image_path(&dir, &stem), [0u8; 4096]).unwrap();
        state.replica_refresh(&stem);
        assert_eq!(state.gauge_snapshot().per_context[0].disk_image_bytes, 4096);
        let _ = fs::remove_dir_all(dir);
    }

    /// On a replica the WAL grows by tailed file copies, never through
    /// the writer's live byte accounting — the refresh must re-stat
    /// both WAL gauges itself, or a cold unpinned `context` the tailer
    /// keeps growing understates `taguru_wal_bytes` until some local
    /// read happens to run `ensure_hot`.
    #[test]
    fn a_replica_refresh_restats_both_wal_gauges() {
        let dir = scratch_dir("replica-refresh-wal-bytes");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        let stem = state.stem_of("sake").unwrap();
        // The tailer's shape: bytes land as plain file writes.
        fs::write(wal_path(&dir, &stem), b"{\"tailed\":1}\n").unwrap();
        fs::write(passages_wal_path(&dir, &stem), b"{\"tailed\":2}\n").unwrap();
        state.replica_refresh(&stem);
        let entry = state.lookup_named("sake").unwrap();
        {
            let inner = entry.inner.read();
            assert_eq!(
                inner.wal_bytes,
                fs::metadata(wal_path(&dir, &stem)).unwrap().len()
            );
            assert_eq!(
                inner.passages_wal_bytes,
                fs::metadata(passages_wal_path(&dir, &stem)).unwrap().len()
            );
        }

        // A vanished WAL is the one honest zero.
        fs::remove_file(wal_path(&dir, &stem)).unwrap();
        fs::remove_file(passages_wal_path(&dir, &stem)).unwrap();
        state.replica_refresh(&stem);
        {
            let inner = entry.inner.read();
            assert_eq!(inner.wal_bytes, 0);
            assert_eq!(inner.passages_wal_bytes, 0);
        }

        // Any OTHER stat failure keeps the last-known value instead of
        // walking a live gauge down to nothing on a transient error.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(wal_path(&dir, &stem), b"{\"tailed\":3}\n").unwrap();
            fs::write(passages_wal_path(&dir, &stem), b"{\"tailed\":4}\n").unwrap();
            state.replica_refresh(&stem);
            let before = {
                let inner = entry.inner.read();
                (inner.wal_bytes, inner.passages_wal_bytes)
            };
            assert_ne!(before, (0, 0));
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
            state.replica_refresh(&stem);
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            let inner = entry.inner.read();
            assert_eq!((inner.wal_bytes, inner.passages_wal_bytes), before);
        }
        let _ = fs::remove_dir_all(dir);
    }

    /// A tailed refresh of a HOT entry drops the slot and bumps the
    /// image generation exactly like an eviction — a staged flush must
    /// see the slot it captured is gone (vacuous on today's replica,
    /// load-bearing the moment anything there ever flushes).
    #[test]
    fn a_replica_refresh_of_a_hot_entry_bumps_the_image_generation() {
        let dir = scratch_dir("replica-refresh-generation");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        state.flush_dirty();
        state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();
        let generation = entry.inner.read().image_generation;
        state.replica_refresh(&entry.id);
        {
            let inner = entry.inner.read();
            assert!(
                !matches!(inner.slot, Slot::Hot(_)),
                "the refresh cools the slot"
            );
            assert_eq!(
                inner.image_generation,
                generation + 1,
                "one refresh of a hot entry, one generation"
            );
        }
        let _ = fs::remove_dir_all(dir);
    }

    const KURA: &str = "00000000-0000-4000-9000-0000000000a1";
    const BRANDNEW: &str = "00000000-0000-4000-9000-0000000000b2";

    /// A replica IS a replica, and its `group` reload actually reads the
    /// manifest-delivered `.group` files into the served map.
    #[test]
    fn a_replica_reload_serves_the_group_files_on_disk() {
        let dir = scratch_dir("replica-group-reload");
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
        assert!(state.is_replica(), "the replica boot must read as one");

        let record = groups::StoredGroup {
            description: "蔵まとめ".to_string(),
            context_ids: std::collections::BTreeSet::from(["sake".to_string()]),
            ..groups::StoredGroup::empty(KURA, "kura")
        };
        groups::write_group(&dir, &record).unwrap();
        // A file the writer could never have produced — a pre-id record
        // under a name stem — is skipped, not served.
        fs::write(dir.join("legacy.group"), br#"{"groups":[]}"#).unwrap();
        state.replica_reload_groups();
        let (_, groups) = state.group_page(None, None, usize::MAX);
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0].id, KURA);
        assert_eq!(groups[0].name, "kura");
        assert_eq!(groups[0].record.context_ids.len(), 1);

        let _ = fs::remove_dir_all(dir);
    }

    /// #617 item 2: a `group` naming a child that no longer has a
    /// (parseable) file must not carry that dangling reference into
    /// `repair_nesting` — its own doc comment requires callers to drop
    /// dangling children first, and the other two callers
    /// (`boot::reconcile_groups`, `inspect`'s shape preview) both do.
    #[test]
    fn a_replica_reload_drops_a_dangling_child_reference_before_repair() {
        let dir = scratch_dir("replica-group-dangling-child");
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

        // `parent` names `child` as a nested group, but `child`'s own
        // file never lands (deleted upstream, or torn on this exact
        // poll) — the shape `repair_nesting`'s precondition exists
        // for.
        let parent = groups::StoredGroup {
            description: "parent".to_string(),
            group_ids: std::collections::BTreeSet::from([BRANDNEW.to_string()]),
            ..groups::StoredGroup::empty(KURA, "parent")
        };
        groups::write_group(&dir, &parent).unwrap();

        state.replica_reload_groups();
        let (_, groups) = state.group_page(None, None, usize::MAX);
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0].name, "parent");
        assert!(
            groups[0].record.group_ids.is_empty(),
            "the dangling child reference must be dropped, not carried into \
             repair_nesting: {groups:?}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// #617 item 3: a `group` whose file fails to parse THE FIRST TIME
    /// this replica ever sees that name has no previous in-memory
    /// version to fall back to — it must stay absent rather than the
    /// fallback silently no-op-ing into an inconsistent state, and a
    /// SIBLING `group` that already existed with a good previous record
    /// must still be kept, unaffected.
    #[test]
    fn a_replica_reload_leaves_a_never_seen_unparseable_group_absent() {
        let dir = scratch_dir("replica-group-new-unparseable");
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

        // An existing, already-loaded group with a good record...
        let kura = groups::StoredGroup {
            description: "蔵まとめ".to_string(),
            ..groups::StoredGroup::empty(KURA, "kura")
        };
        groups::write_group(&dir, &kura).unwrap();
        state.replica_reload_groups();
        assert_eq!(state.group_page(None, None, usize::MAX).1.len(), 1);

        // ...plus a BRAND NEW group whose file is unparseable from the
        // start — this replica has never held a good copy of it.
        fs::write(dir.join(format!("{BRANDNEW}.group")), b"{not json").unwrap();
        state.replica_reload_groups();

        let (_, groups) = state.group_page(None, None, usize::MAX);
        assert_eq!(
            groups.len(),
            1,
            "the never-seen unparseable group must stay absent: {groups:?}"
        );
        assert_eq!(
            groups[0].name, "kura",
            "the sibling with a good record survives"
        );

        // Once a good copy was served, a later torn copy falls back to
        // it instead of vanishing mid-serve.
        fs::write(dir.join(format!("{KURA}.group")), b"{torn").unwrap();
        state.replica_reload_groups();
        let (_, groups) = state.group_page(None, None, usize::MAX);
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0].record.description, "蔵まとめ");

        let _ = fs::remove_dir_all(dir);
    }

    /// #618: `replica_register` was never directly exercised — only
    /// ever called from `Tailer::poll_once`. The hydrator's shared
    /// pass lands the meta before this runs, so registration is a
    /// pure in-memory step reading a file that already exists.
    #[test]
    fn a_replica_register_adds_a_new_context_from_its_landed_meta() {
        let dir = scratch_dir("replica-register-new");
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
        assert!(
            state.lookup_named("sake").is_none(),
            "nothing registered before the tailer touches it"
        );

        let stem = &test_id("sake");
        land_meta(&dir, stem, "sake", "sake");
        state.replica_register(stem);
        assert_eq!(
            state
                .directory_entry("sake")
                .expect("the stem must register")
                .description,
            "sake"
        );

        // Idempotent: a second registration of the same stem must not
        // REPLACE the entry — `lookup` alone would pass even if it did
        // (a fresh entry with the same name still looks up fine), so
        // this pins the actual identity via `Arc::ptr_eq`.
        let first = state.lookup_named("sake").expect("just registered");
        state.replica_register(stem);
        let second = state.lookup_named("sake").expect("still registered");
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "a repeat registration of an already-registered stem must not replace the entry"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// Under ids there is no "undecodable" stem any more (nothing is
    /// decoded): a stem whose sidecar has not landed yet registers
    /// under the stem itself as a display fallback — the same
    /// degraded posture the boot scan takes — instead of being
    /// skipped or panicking (#618's original concern).
    #[test]
    fn a_replica_register_with_no_sidecar_falls_back_to_the_stem_as_name() {
        let dir = scratch_dir("replica-register-undecodable");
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
        let before = state.context_count();
        let stem = test_id("fresh");
        let name = state.replica_register(&stem);
        assert_eq!(
            name.as_deref(),
            Some(stem.as_str()),
            "the fallback name is the stem"
        );
        assert_eq!(
            state.context_count(),
            before + 1,
            "the stem registers even before its sidecar lands"
        );
        assert!(state.directory_entry(&stem).is_some());
        let _ = fs::remove_dir_all(dir);
    }

    /// #618: `replica_deregister` was never directly exercised — only
    /// ever called from `Tailer::poll_once` for a vanished lineage
    /// member.
    #[test]
    fn a_replica_deregister_removes_a_registered_context() {
        let dir = scratch_dir("replica-deregister");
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
        let stem = &test_id("sake");
        land_meta(&dir, stem, "sake", "sake");
        state.replica_register(stem);
        assert!(state.lookup_named("sake").is_some());

        state.replica_deregister(stem);
        assert!(
            state.lookup_named("sake").is_none(),
            "the lineage no longer carrying this context must drop it in memory"
        );

        // A name never registered: a no-op, not a panic.
        state.replica_deregister("never-registered");

        let _ = fs::remove_dir_all(dir);
    }

    /// An upstream rename reaches a replica as a meta change under an
    /// unmoved stem: the tailed refresh must swap the display name
    /// AND re-index it, so the old name stops answering and the new
    /// one resolves — without the entry (or its files) moving.
    #[test]
    fn a_replica_refresh_reindexes_an_upstream_rename() {
        let dir = scratch_dir("replica-refresh-rename");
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
        let stem = &test_id("sake");
        land_meta(&dir, stem, "sake", "d");
        state.replica_register(stem);
        assert!(state.lookup_named("sake").is_some());

        // The writer renamed it; the tailer lands the new meta bytes
        // and refreshes.
        land_meta(&dir, stem, "shochu", "d");
        state.replica_refresh(stem);

        assert!(
            state.lookup_named("sake").is_none(),
            "the old name must stop answering"
        );
        let entry = state
            .lookup_named("shochu")
            .expect("the new name must answer");
        assert_eq!(&entry.id, stem, "same entry, same id — nothing moved");

        let _ = fs::remove_dir_all(dir);
    }

    /// A tailed family the boot scan would refuse is refused here too
    /// rather than registered under a stem no `/contexts/{id}` path can
    /// address: a non-id stem (pre-ADR 0045 data) whatever its sidecar
    /// says, and a pre-id sidecar under a real id.
    #[test]
    fn a_replica_register_refuses_a_non_id_stem_and_a_pre_id_sidecar() {
        let dir = scratch_dir("replica-register-refusals");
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
        assert_eq!(state.replica_register("sake"), None, "no sidecar at all");
        land_meta(&dir, "ctx_a", "ctx_a", "d");
        assert_eq!(
            state.replica_register("ctx_a"),
            None,
            "a sidecar recording its own non-id stem"
        );
        let pre_id = test_id("pre-id");
        fs::write(meta_path(&dir, &pre_id), br#"{"name":"sake"}"#).unwrap();
        assert_eq!(state.replica_register(&pre_id), None, "a pre-id sidecar");
        assert_eq!(state.context_count(), 0, "nothing registered");
        let _ = fs::remove_dir_all(dir);
    }

    /// The tailer's register (of an already-registered stem) and
    /// deregister read the entry's name only after dropping the
    /// registry guard: a load holding that entry's write lock must not
    /// park them on the registry, where every lookup would queue up
    /// behind them.
    #[test]
    fn the_tailer_never_waits_on_an_entry_while_holding_the_registry() {
        let dir = scratch_dir("replica-lock-order");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();
        let entry = state.lookup_id(&id).unwrap();

        let (registry_free, name) = registry_free_while_entry_locked(&state, &entry, {
            let id = id.clone();
            move |state: &AppState| state.replica_register(&id)
        });
        assert!(
            registry_free,
            "replica_register held the registry lock while parked on the entry lock"
        );
        assert_eq!(name.as_deref(), Some("sake"));

        let (registry_free, name) = registry_free_while_entry_locked(&state, &entry, {
            let id = id.clone();
            move |state: &AppState| state.replica_deregister(&id)
        });
        assert!(
            registry_free,
            "replica_deregister held the registry lock while parked on the entry lock"
        );
        assert_eq!(name.as_deref(), Some("sake"));
        assert!(!state.context_id_exists(&id), "the deregister went through");
        assert!(
            entry.lock_unless_deleted().is_none(),
            "and tombstoned the entry"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// `tailed_rename` is what makes a tailed refresh a rename — and
    /// what keeps a same-name refresh from being one. Pinned directly
    /// because inside `replica_refresh` a wrongly-firing arm is a
    /// behavioral no-op (see the function's own doc).
    #[test]
    fn tailed_rename_fires_only_on_a_genuinely_different_name() {
        assert_eq!(
            tailed_rename(Some("shochu".to_string()), "sake"),
            Some("shochu".to_string())
        );
        assert_eq!(tailed_rename(Some("sake".to_string()), "sake"), None);
        assert_eq!(tailed_rename(None, "sake"), None);
    }

    const RECORD_OF_AN_OLDER_VERSION: &str =
        r#"{"url":"file://bucket","claimed_generation":null,"hydrated_from":1}"#;

    fn cache_with_one_context(tag: &str) -> PathBuf {
        let dir = scratch_dir(tag);
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        let sake = state.id_of("sake");
        let edges = ["杜氏", "蔵人"].map(|who| assoc_op("蔵", who, "高瀬", 1.0, Some("doc")));
        let added = state.add_associations(&sake, edges.into(), Deadline::unbounded());
        added.unwrap().unwrap();
        let aliases = BTreeMap::from([("kura".to_string(), "蔵".to_string())]);
        let added = state.add_aliases(&sake, &aliases, &BTreeMap::new());
        added.unwrap().unwrap();
        let passages = plain(BTreeMap::from([("doc".into(), "杜氏は高瀬。".into())]));
        state.store_passages(&sake, passages).unwrap().unwrap();
        annotate(&state, "note").unwrap();
        create_group(&state, Some(GROUP), "drinks").unwrap();
        state.flush_dirty();
        drop(state);
        fs::write(dir.join(REPLICATION_RECORD), RECORD_OF_AN_OLDER_VERSION).unwrap();
        dir
    }

    const GROUP: &str = "00000000-0000-4000-8000-0000000000aa";

    fn annotate(
        state: &AppState,
        body: &str,
    ) -> Result<crate::passages::Annotation, AnnotationWriteError> {
        let sake = state.id_of("sake");
        let written = state.annotate(&sake, "doc", None, body.to_string(), None);
        written.unwrap()
    }

    fn create_group(
        state: &AppState,
        id: Option<&str>,
        name: &str,
    ) -> Result<GroupView, CreateGroupError> {
        state.create_group(id, name, String::new(), BTreeSet::new(), BTreeSet::new())
    }

    fn annotation_on_doc(state: &AppState) -> crate::passages::Annotation {
        let held = state.annotations(&state.id_of("sake"), "doc");
        held.unwrap().unwrap().remove(0).annotation
    }

    fn describe(state: &AppState, description: &str) -> io::Result<ContextMeta> {
        let description = Some(description.to_string());
        let updated = state.update_meta(&state.id_of("sake"), description, None, None, None);
        updated.unwrap()
    }

    fn restored_group(name: &str) -> groups::StoredGroup {
        groups::StoredGroup::empty(GROUP, name)
    }

    fn holds_unshipped_writes(dir: &Path) -> bool {
        let record = crate::ship::read_replication_record(dir).unwrap().unwrap();
        record.has_served_unclaimed("file://bucket")
    }

    type Write = fn(&AppState, &str) -> bool;

    const WRITES: [(&str, Write); 18] = [
        ("add an association", |state, sake| {
            let edge = vec![assoc_op("蔵", "創業", "1688", 1.0, None)];
            let added = state.add_associations(sake, edge, Deadline::unbounded());
            added.is_ok()
        }),
        ("retract an association", |state, sake| {
            let retracted = state.retract_association(sake, "蔵", "杜氏", "高瀬");
            retracted.is_ok()
        }),
        ("retract a source", |state, sake| {
            state.retract_source(sake, "doc").is_ok()
        }),
        ("add an alias", |state, sake| {
            let alias = BTreeMap::from([("brewery".to_string(), "蔵".to_string())]);
            state.add_aliases(sake, &alias, &BTreeMap::new()).is_ok()
        }),
        ("remove an alias", |state, sake| {
            state.remove_aliases(sake, &["kura".into()], &[]).is_ok()
        }),
        ("store a passage", |state, sake| {
            let passage = plain(BTreeMap::from([("new".into(), "text".into())]));
            state.store_passages(sake, passage).unwrap().is_ok()
        }),
        ("annotate", |state, _| annotate(state, "another").is_ok()),
        ("restore annotations", |state, sake| {
            let mut restored = annotation_on_doc(state);
            restored.id = "restored".to_string();
            state.restore_annotations(sake, "doc", &[restored]).is_ok()
        }),
        ("delete an annotation", |state, sake| {
            let id = annotation_on_doc(state).id;
            state.delete_annotation(sake, &id).unwrap().is_ok()
        }),
        ("create a context", |state, _| {
            state.create("beer", ContextMeta::default()).is_ok()
        }),
        ("rename a context", |state, sake| {
            state.rename_context(sake, "nihonshu").is_ok()
        }),
        ("describe a context", |state, _| {
            describe(state, "new").is_ok()
        }),
        ("install a schema", |state, sake| {
            let document = crate::schema::SchemaDocument {
                record_type: crate::schema::SchemaType::Schema,
                version: Some(crate::format::FORMAT_VERSION.to_string()),
                mode: crate::schema::SchemaMode::Warn,
                closed_labels: false,
                types: BTreeMap::new(),
                relations: BTreeMap::new(),
            };
            let schema = crate::schema::install(document).unwrap();
            state.put_schema(sake, schema).unwrap().is_ok()
        }),
        ("delete a context", |state, sake| {
            state.delete(sake).unwrap().is_ok()
        }),
        ("create a group", |state, _| {
            create_group(state, None, "food").is_ok()
        }),
        ("rename a group", |state, _| {
            state.rename_group(GROUP, "food").is_ok()
        }),
        ("restore a group", |state, _| {
            let records = [restored_group("restored")];
            state
                .restore_groups(&records, Deadline::unbounded())
                .is_ok()
        }),
        ("delete a group", |state, _| {
            state.delete_group(GROUP).unwrap().1.is_ok()
        }),
    ];

    #[test]
    fn the_first_write_without_the_bucket_is_recorded_before_it_is_acknowledged() {
        for wal_enabled in [true, false] {
            for (what, write) in WRITES {
                let dir = cache_with_one_context("unshipped-write");
                let options = BootOptions {
                    wal_enabled,
                    ..BootOptions::default()
                };
                let state = AppState::boot_with(dir.clone(), usize::MAX, None, options).unwrap();
                assert!(!holds_unshipped_writes(&dir), "{what}: too early");
                assert!(write(&state, &state.id_of("sake")), "{what}");
                assert!(holds_unshipped_writes(&dir), "{what}");
                let _ = fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn a_write_that_cannot_be_recorded_is_refused() {
        for (what, write) in WRITES {
            let dir = cache_with_one_context("unrecordable-write");
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            let record = dir.join(REPLICATION_RECORD);
            fs::remove_file(&record).unwrap();
            fs::create_dir(&record).unwrap();

            let sake = state.id_of("sake");
            assert!(!write(&state, &sake), "{what}");
            assert!(state.context_id_exists(&sake), "{what}");
            let members = state.group(GROUP).map(|group| group.name);
            assert_eq!(members.as_deref(), Some("drinks"), "{what}");
            assert!(dir.join(format!("{sake}.ctx")).exists(), "{what}");

            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn what_the_server_writes_on_its_own_is_no_unshipped_write() {
        let dir = cache_with_one_context("only-read-from");
        let calls = Arc::default();
        let embedder = Arc::new(MockEmbeddings::fruity(&calls));
        let state = boot_for_passage_embedding(&dir, embedder, usize::MAX);
        let sake = state.id_of("sake");
        let deadline = Deadline::unbounded();

        let read = state.read_context(&sake, |context| context.count_source_edges("doc"));
        assert_eq!(read.unwrap(), 2);
        let passages = state.lookup_passages(&sake, &["doc".to_string()]);
        assert_eq!(passages.unwrap().unwrap().0.len(), 1);
        state.note_read(&sake, false);
        state.persist_usage();
        state.flush_dirty();
        state.refresh_embeddings(&sake, deadline).unwrap().unwrap();
        let embedded = state.refresh_passage_embeddings(&sake, deadline);
        embedded.unwrap().unwrap();
        assert!(calls.load(Ordering::Relaxed) > 0);
        state.compact_context(&sake, deadline).unwrap();
        state.rename_context(&sake, "sake").unwrap();
        describe(&state, "").unwrap();
        state.restore_annotations(&sake, "doc", &[]).unwrap();
        let unknown = state.delete_annotation(&sake, "unknown").unwrap();
        assert_eq!(unknown.unwrap(), None);
        let body = "note".to_string();
        let refused = state.annotate(&sake, "unknown", None, body, None);
        refused.unwrap().unwrap_err();
        let nothing = state.add_associations(&sake, Vec::new(), deadline);
        nothing.unwrap().unwrap();
        let unchanged = state.restore_groups(&[restored_group("drinks")], deadline);
        unchanged.unwrap();
        let entry = state.lookup_named("sake").unwrap();
        assert!(state.evict_entry("sake", &entry));
        drop((entry, state));

        let record = fs::read_to_string(dir.join(REPLICATION_RECORD)).unwrap();
        assert_eq!(record, RECORD_OF_AN_OLDER_VERSION);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_directory_without_a_usable_record_takes_writes_and_gains_none() {
        for record in [None, Some("not a record")] {
            let dir = cache_with_one_context("never-a-cache");
            let path = dir.join(REPLICATION_RECORD);
            fs::remove_file(&path).unwrap();
            if let Some(record) = record {
                fs::write(&path, record).unwrap();
            }
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

            state.create("beer", ContextMeta::default()).unwrap();

            assert_eq!(fs::read_to_string(&path).ok().as_deref(), record);
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_writer_that_ships_does_not_record_its_writes_as_unshipped() {
        let dir = cache_with_one_context("shipping-writer");
        let progress = crate::ship::ShipProgress::new(DEFAULT_WAL_MAX_BYTES);
        let options = BootOptions {
            ship_progress: Some(Arc::new(progress)),
            ..BootOptions::default()
        };
        let state = AppState::boot_with(dir.clone(), usize::MAX, None, options).unwrap();

        state.create("beer", ContextMeta::default()).unwrap();

        assert!(!holds_unshipped_writes(&dir));
        let _ = fs::remove_dir_all(dir);
    }
}
