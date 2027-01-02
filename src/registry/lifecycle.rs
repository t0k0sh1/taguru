use super::*;

/// One id held in a reservation set (`pending_creates` or
/// `pending_deletes`) for as long as this lives — released by `Drop` on
/// every exit path (a normal return, an early `?`, a panic unwind), so
/// no failed operation can leave its id reserved until restart. A
/// reservation claimed with `settled` wakes every waiter on it once
/// released.
struct IdReservation<'set> {
    set: &'set Mutex<HashSet<String>>,
    settled: Option<&'set parking_lot::Condvar>,
    id: String,
}

impl<'set> IdReservation<'set> {
    /// Reserves `id` in `set`, or `None` when someone already holds it.
    fn claim(set: &'set Mutex<HashSet<String>>, id: &str) -> Option<Self> {
        Self::claim_with(set, None, id)
    }

    /// [`Self::claim`], notifying `settled` on release.
    fn claim_notifying(
        set: &'set Mutex<HashSet<String>>,
        settled: &'set parking_lot::Condvar,
        id: &str,
    ) -> Option<Self> {
        Self::claim_with(set, Some(settled), id)
    }

    fn claim_with(
        set: &'set Mutex<HashSet<String>>,
        settled: Option<&'set parking_lot::Condvar>,
        id: &str,
    ) -> Option<Self> {
        set.lock().insert(id.to_string()).then(|| Self {
            set,
            settled,
            id: id.to_string(),
        })
    }
}

impl Drop for IdReservation<'_> {
    fn drop(&mut self) {
        self.set.lock().remove(&self.id);
        if let Some(settled) = self.settled {
            settled.notify_all();
        }
    }
}

// Test-only checkpoint between a rename's two halves (the entry's name
// swap and the index move) — the window two unserialized renames of
// one `context` used to interleave in. A closure, not a barrier: with
// `Entry::rename` doing its job a second rename cannot reach this point
// while the first is parked here, so the test's hook waits for it with
// a timeout instead of a rendezvous that would deadlock.
#[cfg(test)]
thread_local! {
    static RENAME_HALVES_CHECKPOINT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Arms [`hit_rename_halves_checkpoint`] on the CALLING thread: its next
/// rename that swaps a name runs `hook` before moving the index.
#[cfg(test)]
fn arm_rename_halves_checkpoint(hook: impl FnOnce() + 'static) {
    RENAME_HALVES_CHECKPOINT.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
fn hit_rename_halves_checkpoint() {
    if let Some(hook) = RENAME_HALVES_CHECKPOINT.with(|cell| cell.borrow_mut().take()) {
        hook();
    }
}

#[cfg(not(test))]
#[mutants::skip] // dead under cfg(test) — mirrors passages.rs's hit_quota_write_checkpoint
fn hit_rename_halves_checkpoint() {}

impl AppState {
    /// Registers an empty `context` under a freshly minted id and
    /// persists it immediately, so its existence (and description)
    /// survives a crash from the moment the create call returns —
    /// which hands back the minted id, the only address the wire has
    /// for the new `context` (#964). A persistence failure fails the
    /// create.
    ///
    /// No uniqueness check: names are display strings and duplicates
    /// are allowed (issue #961 decision 1) — `POST /contexts` of a
    /// name already in use mints a second, distinct `context`. That is
    /// also why no reservation set is needed here anymore: the stem is
    /// a UUID minted right here, so no concurrent create, delete, or
    /// rename can be working on the same file family. The import
    /// header's `create` block brings its own id and goes through
    /// [`AppState::create_if_absent`] instead.
    ///
    /// The registry lock is NOT held across the disk work
    /// (`save_files`' fsyncs — seconds on slow storage, behind which
    /// every operation on every `context` would otherwise stall): the
    /// files are written unlocked and the entry lands in one short
    /// critical section afterwards.
    ///
    /// No stale-leftover sweep, unlike every release before ids: the
    /// stem is a UUID minted right here, so no earlier generation —
    /// half-deleted, half-restored, or otherwise — can have files,
    /// markers, or a WAL sitting under it. (What CAN linger is the
    /// reverse: a create that crashes between `write_meta` and the
    /// image landing leaves an orphan sidecar under a stem no boot
    /// will ever register, invisible and inert. The old
    /// same-name-same-stem model recycled those on the next create;
    /// the id model just leaves a few bytes behind.)
    pub fn create(&self, name: &str, meta: ContextMeta) -> Result<String, CreateError> {
        let id = mint_context_id();
        self.create_registered(&id, name, meta)?;
        Ok(id)
    }

    /// The body shared by [`Self::create`] (a minted `id`) and
    /// [`Self::create_if_absent`] (the import header's own `id`):
    /// persist the family under `id`, then register it.
    fn create_registered(
        &self,
        id: &str,
        name: &str,
        meta: ContextMeta,
    ) -> Result<(), CreateError> {
        // An empty name would render every listing row and log line
        // blank — refuse it at the lowest boundary, so no entrance
        // (import, direct call) can conjure one.
        if name.is_empty() {
            return Err(CreateError::InvalidName);
        }
        let (stats, usage, context) = self.create_files(id, name, &meta)?;
        self.0.registry.write().insert(
            name,
            Arc::new(Entry::new(
                id.to_string(),
                Incarnation::created_now(),
                name.to_string(),
                meta,
                stats,
                Slot::Hot(Box::new(context)),
                0,
                0,
                usage,
                ContextRevision::default(),
                // A brand-new generation never has a schema, and no
                // earlier generation's stray file is there to inherit
                // one from: a minted stem never had a family, and
                // `create_if_absent` clears a reused one first.
                None,
                None,
            )),
        );
        Ok(())
    }

    /// The import header's create semantics (#965 decision 2): exactly
    /// one `context` per `id`, however many batches race. A `context`
    /// already registered under `id` is the answer (`Ok(false)` — the
    /// header's `create` block is ignored, never a rename or a
    /// reconfiguration); otherwise the family is created under THE
    /// HEADER'S id, so an export restored here keeps the id every
    /// other record points at. The id is reserved in `pending_creates`
    /// for the disk work's duration, so a concurrent batch of the same
    /// stream never writes the same family twice: it waits for the
    /// winner to settle, then answers `Ok(false)` once the winner has
    /// registered — or, if the winner failed, tries the create itself.
    ///
    /// Unlike [`Self::create`], the stem here is NOT freshly minted —
    /// import headers and derived ids (`derived_context_id`'s analysis
    /// artifacts) recreate a deleted id on purpose — so the clean-slate
    /// argument does not hold, three ways:
    /// - an image already on disk under an id the registry does not
    ///   know (a context whose load failed hard enough to be left
    ///   unregistered) refuses with `Io` rather than being written over;
    /// - an id a [`Self::delete`] is still unlinking (`pending_deletes`)
    ///   refuses with `Io`: landing now would put the fresh family into
    ///   the tail of that delete's unlink loop. The caller retries once
    ///   the delete has answered;
    /// - what an earlier family under the id left behind is cleared
    ///   before anything is written ([`Self::clear_stale_family`]).
    pub fn create_if_absent(
        &self,
        id: &str,
        name: &str,
        meta: ContextMeta,
    ) -> Result<bool, CreateError> {
        if name.is_empty() {
            return Err(CreateError::InvalidName);
        }
        let _reservation = loop {
            {
                let registry = self.0.registry.read();
                if registry.get_id(id).is_some() {
                    return Ok(false);
                }
                // Both sets are consulted under the registry read guard:
                // `delete` enters `pending_deletes` under the WRITE guard,
                // in the same section that unregisters the id, so "not
                // registered and not being deleted" is one observation;
                // and two create_if_absent calls of one id cannot both
                // claim `pending_creates`.
                if self.0.pending_deletes.lock().contains(id) {
                    return Err(CreateError::Io(io::Error::other(format!(
                        "context id {id} is still being deleted; retry once the delete has completed"
                    ))));
                }
                if let Some(reservation) = IdReservation::claim_notifying(
                    &self.0.pending_creates,
                    &self.0.creates_settled,
                    id,
                ) {
                    break reservation;
                }
            }
            // Another create holds the id and is still writing its
            // family. Answering `false` now would send the caller on to
            // a context that is not registered yet; wait (with the
            // registry guard released — the winner needs it to
            // register) until the reservation is gone, then look again.
            let mut pending = self.0.pending_creates.lock();
            while pending.contains(id) {
                self.0.creates_settled.wait(&mut pending);
            }
        };
        if image_path(&self.0.data_dir, id).exists() {
            return Err(CreateError::Io(io::Error::other(format!(
                "files for context id {id} already exist in the data directory but no \
                 context is registered under it"
            ))));
        }
        self.clear_stale_family(id).map_err(CreateError::Io)?;
        // Registered before the reservation drops, so a waiting batch
        // of the same id wakes to "registered" — never to a gap that
        // would create twice.
        self.create_registered(id, name, meta)?;
        Ok(true)
    }

    /// Clears what an earlier family under `id` may have left behind
    /// before [`Self::create_if_absent`] writes a fresh one there: a
    /// delete that failed partway leaves its `.deleted` marker plus
    /// whichever of the WAL lanes, sidecars, schema file, and import
    /// markers it could not unlink, and a create that crashed before its
    /// image landed leaves an orphan sidecar. Inherited, the marker
    /// would have the next boot delete the new `context`, an old WAL
    /// would replay into it, a stray schema file would fail its digest
    /// check and refuse the whole boot, and an old import marker would
    /// report a tear it never had.
    ///
    /// The caller holds the id's `pending_creates` reservation and has
    /// seen no image, no registration, and no delete in flight, so
    /// nothing else is working under this stem. The family files and
    /// import markers go first and the `.deleted` marker last — a crash
    /// midway leaves the marker, and boot's resume finishes the same
    /// sweep — and `save_files`' parent-directory fsync makes the
    /// unlinks durable before the new image can commit. A leftover that
    /// cannot be removed fails the create: registering on top of it
    /// would hand out a `context` haunted by the old generation.
    fn clear_stale_family(&self, id: &str) -> io::Result<()> {
        let dir = &self.0.data_dir;
        let stale = context_files(id)
            .into_iter()
            .map(|file| dir.join(file))
            .chain(import_marker_paths(dir, id))
            .chain(std::iter::once(hydrating_marker_path(dir, id)))
            .chain(std::iter::once(deleted_marker_path(dir, id)));
        for path in stale {
            if let Err(error) = remove_persisted_file(&path)
                && error.kind() != io::ErrorKind::NotFound
            {
                return Err(error);
            }
        }
        Ok(())
    }

    /// The disk half of [`AppState::create`] and
    /// [`AppState::create_if_absent`], run WITHOUT the registry lock —
    /// nothing else can be writing under `id` meanwhile (a freshly
    /// minted one is unique; a caller-supplied one is reserved in
    /// `pending_creates`). `save_files` lands the image last, so a
    /// crash anywhere before it commits leaves no image and nothing
    /// registers (the scan keys on `.ctx`).
    ///
    /// A reported failure, unlike a crash, can leave the image fully
    /// in place: `write_atomic` answers `Err` when the parent-directory
    /// fsync fails AFTER its rename already published the file. Left
    /// there, the family would boot next time although `create` told
    /// its caller it failed — and until then every `create_if_absent`
    /// retry of the id would refuse on "files already exist but no
    /// context is registered". So a failure unlinks whatever of the
    /// two files this call may have published, best-effort; nothing
    /// else can own them (the same exclusivity argument as above).
    fn create_files(
        &self,
        id: &str,
        name: &str,
        meta: &ContextMeta,
    ) -> Result<(ContextStats, ContextUsage, Context), CreateError> {
        let mut context = Context::default();
        context.set_dice_floor(meta.dice_floor);
        let stats = ContextStats::of(&context);
        let usage = ContextUsage::default();
        // A fresh context starts its revision at zeros — which also
        // means a delete-recreate of the same name RESTARTS the
        // counters; a cache keyed on them must treat that as a new
        // lineage (see ContextRevision's doc).
        self.record_unshipped_write().map_err(CreateError::Io)?;
        save_files(
            &self.0.data_dir,
            id,
            name,
            meta,
            &stats,
            &usage,
            ContextRevision::default(),
            None,
            &context,
        )
        .map_err(|error| {
            self.discard_created_files(id);
            CreateError::Io(error)
        })?;
        Ok((stats, usage, context))
    }

    /// [`Self::create_files`]' failure cleanup. Image first — the
    /// reverse of `save_files`' publish order — so a crash midway
    /// leaves at worst the inert orphan sidecar a crashed create
    /// always could, never an image whose sidecar is gone. A file that
    /// is already absent is the ordinary case (the failure struck
    /// before it landed); any other unlink or fsync error is only
    /// logged, since the create's own error is what the caller needs.
    fn discard_created_files(&self, id: &str) {
        let dir = &self.0.data_dir;
        for path in [image_path(dir, id), meta_path(dir, id)] {
            // The boot sweeps' helper: `NotFound` is the goal reached,
            // anything else is warned about and left for the operator.
            super::boot::remove_persisted_file_quietly(
                &path,
                "failed create left this file behind",
            );
        }
        // Make the unlinks durable too: a crash that forgot them would
        // resurrect exactly the family this cleanup exists to remove.
        if let Err(cleanup_error) = crate::storage::fsync_dir(dir) {
            tracing::warn!(
                context = %id, cleanup_error = %cleanup_error,
                "failed create's cleanup not made durable"
            );
        }
    }

    /// Removes a `context` from the registry and deletes its files. The
    /// entry's lock is taken after the removal — waiting out any
    /// in-flight operation — and the slot becomes a tombstone under
    /// it: a flusher, evictor, or writer whose handle predates the
    /// removal finds [`Slot::Deleted`] when it finally locks, and
    /// backs off instead of recreating the files. Any unflushed writes
    /// are discarded — deletion destroys the `context`.
    ///
    /// The id enters `pending_deletes` in the same critical section
    /// that unregisters it and leaves only after the unlink loop: a
    /// minted id is never reused, but an import header or a derived id
    /// can recreate this one through [`AppState::create_if_absent`],
    /// which refuses while the reservation stands — so no new family
    /// can appear under the tail of this one's removals.
    pub fn delete(&self, id: &str) -> Option<Result<(), DeleteError>> {
        self.lookup_id(id)?;
        if let Err(error) = self.record_unshipped_write() {
            return Some(Err(DeleteError::Unrecorded(error)));
        }
        let (entry, name, _reservation) = {
            let mut registry = self.0.registry.write();
            // The name hint is the index's own reverse scan: `inner`
            // must not be locked while the registry lock is held (the
            // table's locking contract), and `remove_id`'s fallback
            // covers a hint gone stale anyway.
            let name = registry.name_of(id)?;
            let entry = registry.remove_id(id, &name)?;
            // Always claimable: a second delete finds the id already
            // unregistered above, and `create_if_absent` cannot
            // re-register it while this reservation exists.
            let reservation = IdReservation::claim(&self.0.pending_deletes, id);
            (entry, name, reservation)
        };
        let mut in_flight = entry.inner.write();
        self.tombstone_locked(&mut in_flight, &entry);
        // Under the entry lock, after the tombstone: a flush racing this
        // delete publishes (and records) only under this lock, and backs
        // off once it sees `Deleted`, so nothing re-adds the id after.
        self.0.metrics.forget_flush(&entry.id);
        // The rest of this function is disk I/O (marker, group sweep,
        // unlinks), guarded by the `pending_deletes` reservation, not
        // by `inner`: the entry is out of the registry (nothing new can
        // address it), a same-id create refuses while the reservation
        // stands, and a rename that raced this far finds the tombstone
        // under `inner` and backs off.
        drop(in_flight);
        let stem = entry.id.clone();
        // The durable half of the acknowledgment: while this marker
        // exists, boot resumes the unlinks — so a partial failure here
        // (a held handle, a flaky mount) can leak bytes only until the
        // next start, and a surviving `.ctx` can never resurrect a
        // context the API reported gone. Written before the first
        // unlink; removed only after the last one succeeds.
        let marker = deleted_marker_path(&self.0.data_dir, &stem);
        if let Err(error) = write_atomic(&marker, b"") {
            tracing::warn!(context = %name, %error, "deletion marker not persisted; a partial delete would not resume at boot");
        }
        // A lazy bucket boot: the bucket's copy of this family must
        // not re-materialize after the unlinks below — veto waits out
        // any in-flight hydration so the two cannot interleave.
        // Nothing needs hydrating FIRST: files that never became local
        // were never shipped into this generation, and the manifest
        // gate (`Hydrator::drained`) keeps this generation
        // un-restorable until every family settles one way or the
        // other, so the deleted family cannot resurrect from either
        // generation.
        let mut outcome =
            crate::hydrate::abandon_family(self.0.hydrator.as_deref(), &self.0.data_dir, &stem);
        // Membership must not outlive the member: drop the name from
        // every group now, before the unlink loop's disk time. Best
        // effort — the delete's own durability rides on the marker
        // alone, and a sweep that could not persist is healed by the
        // next boot's reconciliation.
        self.sweep_context_from_groups(&stem);
        for file in context_files(&stem) {
            if let Err(error) = remove_persisted_file(self.0.data_dir.join(file))
                && error.kind() != io::ErrorKind::NotFound
            {
                outcome = Err(error);
            }
        }
        // Import markers go with the family: deletion makes any
        // half-applied batch moot, and a survivor would have boot
        // report a tear in a context that no longer exists. Same
        // failure handling as the fixed files — a miss keeps the
        // `.deleted` marker, and boot finishes the job.
        for path in import_marker_paths(&self.0.data_dir, &stem) {
            if let Err(error) = remove_persisted_file(&path)
                && error.kind() != io::ErrorKind::NotFound
            {
                outcome = Err(error);
            }
        }
        if outcome.is_ok() {
            let _ = remove_persisted_file(&marker);
        }
        Some(outcome.map_err(DeleteError::Io))
    }

    /// Renames a `context`: under ids (ADR 0045) a rename is a display-
    /// name change and nothing else — the file family stays where it
    /// is (the stem is the id), so the marker/move/resume machinery
    /// renames used to need is gone, and so is the `group` rewrite
    /// (#965): records hold member ids, which a rename never changes.
    /// What remains is: persist the new name into the sidecar (the
    /// name's one durable home) and move the id between the two names
    /// in the registry's index.
    ///
    /// No availability check and no reservation: the destination name
    /// may already be in use (issue #961 decision 1 — names are not
    /// unique), so there is nothing for a concurrent create or rename
    /// of ANOTHER `context` to collide with. Two renames of the SAME
    /// `context` are serialized end to end by `Entry::rename`, so the
    /// index always moves from the name the sidecar held to the one it
    /// now holds. The sidecar write happens under the entry
    /// lock and BEFORE the index moves: a success response always
    /// means the new name is durable, and a crash mid-call leaves at
    /// worst a sidecar already renamed whose index entry still says
    /// the old name — the next boot reads the sidecar and registers
    /// the new name, exactly what the caller was about to be told.
    pub fn rename_context(&self, id: &str, to: &str) -> Result<(), RenameContextError> {
        if to.is_empty() {
            return Err(RenameContextError::InvalidName);
        }
        let Some(entry) = self.lookup_id(id) else {
            return Err(RenameContextError::NotFound);
        };
        // Held across both halves below — see `Entry::rename` for the
        // interleaving that would otherwise leave a stale index row.
        let _serialized = entry.rename.lock();
        let from = match self.rename_entry(&entry, to)? {
            // A self-rename: the index has nothing to move.
            None => return Ok(()),
            Some(previous) => previous,
        };
        hit_rename_halves_checkpoint();
        {
            let mut registry = self.0.registry.write();
            // A delete that raced this rename has already unindexed
            // the entry — reindexing here would resurrect a name row
            // for an id the table no longer holds.
            if registry.get_id(id).is_some() {
                registry.reindex(id, &from, to);
            }
        }
        Ok(())
    }

    /// The entry half of [`AppState::rename_context`]: swaps
    /// `EntryInner::name` and persists the sidecar under the entry's
    /// unchanged id, rolling the in-memory name back if the write
    /// fails — so memory and the sidecar can only disagree over a
    /// crash, never over a reported error. Hands the previous name
    /// back (the index move and the group rewrite need it), or `None`
    /// for a self-rename, which only writes the sidecar again. The current name is
    /// read under the same entry lock as the swap, so "self-rename"
    /// is judged against the name the sidecar actually holds.
    fn rename_entry(&self, entry: &Entry, to: &str) -> Result<Option<String>, RenameContextError> {
        let Some(mut guard) = entry.lock_unless_deleted() else {
            // A delete won the race after the resolve above; to its
            // caller the name is simply gone.
            return Err(RenameContextError::NotFound);
        };
        let inner = &mut *guard;
        if inner.name == to {
            self.write_sidecar(entry, inner)
                .map_err(RenameContextError::Io)?;
            return Ok(None);
        }
        self.record_unshipped_write()
            .map_err(RenameContextError::Io)?;
        let previous = std::mem::replace(&mut inner.name, to.to_string());
        // The revision counters deliberately do NOT move: a rename is
        // the same content under a new name, exactly as before ids —
        // caches keyed by name stop matching on their own, and the
        // group fingerprint stays the same (it hashes each member's
        // id and these counters, never its name).
        if let Err(error) = self.write_sidecar(entry, inner) {
            inner.name = previous;
            self.restore_published_sidecar(entry, inner, &error);
            return Err(RenameContextError::Io(error));
        }
        Ok(Some(previous))
    }

    fn write_sidecar(&self, entry: &Entry, inner: &EntryInner) -> io::Result<()> {
        write_meta(
            &self.0.data_dir,
            &entry.id,
            &inner.name,
            &inner.meta,
            &inner.stats,
            &entry.usage.snapshot(),
            entry.sidecar_revision(inner, self.0.wal_enabled),
            inner.schema_digest.as_deref(),
        )
    }

    fn restore_sidecar(&self, entry: &Entry, inner: &EntryInner) -> bool {
        let restored = self.write_sidecar(entry, inner);
        if restored.is_err() {
            entry.usage_dirty.store(true, Ordering::Relaxed);
        }
        restored_or_warn(&entry.id, "sidecar", restored)
    }

    fn restore_published_sidecar(
        &self,
        entry: &Entry,
        inner: &EntryInner,
        failure: &io::Error,
    ) -> bool {
        !crate::storage::is_published_unsynced(failure) || self.restore_sidecar(entry, inner)
    }
}

impl AppState {
    /// Updates the description and/or pin flag, persisting the sidecar
    /// immediately. Pinning loads the `context` now (pinned means
    /// resident); unpinning subjects it to the cache budget again.
    pub fn update_meta(
        &self,
        id: &str,
        description: Option<String>,
        pinned: Option<bool>,
        dice_floor: Option<f64>,
        semantic_floor: Option<f32>,
    ) -> Option<io::Result<ContextMeta>> {
        let entry = self.lookup_id(id)?;
        let outcome = {
            // A `None` means a delete won the lock first: don't
            // recreate the sidecar it just removed.
            let mut guard = entry.lock_unless_deleted()?;
            let inner = &mut *guard;
            // Saved so a load or persist failure below can restore the
            // pre-call state — without it, memory would hold fields
            // that never reached the sidecar, and a later, unrelated
            // successful update would persist them as a side effect.
            let previous = inner.meta.clone();
            if let Some(description) = description {
                inner.meta.description = description;
            }
            if let Some(pinned) = pinned {
                inner.meta.pinned = pinned;
            }
            if let Some(floor) = dice_floor {
                inner.meta.dice_floor = Some(floor.clamp(0.0, 1.0));
                // A loaded context picks the new floor up immediately;
                // a cold one gets it on its next load.
                if let Slot::Hot(context) = &mut inner.slot {
                    context.set_dice_floor(inner.meta.dice_floor);
                }
            }
            if let Some(floor) = semantic_floor {
                // Read at query time from the meta; nothing to push into
                // the loaded context.
                inner.meta.semantic_floor = Some(floor.clamp(0.0, 1.0));
            }
            if inner.meta.pinned
                && let Err(error) = ensure_hot(
                    &self.0.data_dir,
                    &entry.id,
                    inner,
                    &self.0.metrics,
                    self.0.hydrator.as_deref(),
                )
            {
                rollback_meta(inner, previous);
                self.recount_entry(inner);
                return Some(Err(io::Error::other(error)));
            }
            // A pin toggle moves the entry into or out of the budget's
            // world; the estimate must follow.
            self.recount_entry(inner);
            // Bump-and-persist atomically: the config revision rides
            // the same sidecar write as the change it tracks, and both
            // roll back together below — so a served bump always means
            // the new meta is durable. A PATCH that changed nothing
            // bumps nothing: idempotent updates must not churn caches.
            let changed = inner.meta != previous;
            if changed {
                inner.config_revision += 1;
            }
            let recorded = match changed {
                true => self.record_unshipped_write(),
                false => Ok(()),
            };
            let result = recorded
                .and_then(|()| self.write_sidecar(&entry, inner))
                .map(|()| inner.meta.clone());
            if let Err(error) = &result {
                if changed {
                    inner.config_revision -= 1;
                }
                rollback_meta(inner, previous);
                self.recount_entry(inner);
                self.restore_published_sidecar(&entry, inner, error);
            }
            result
        };
        self.enforce_budget(&entry.id);
        Some(outcome)
    }

    /// The resident schema for `name` — `Ok(None)` for a schema-free
    /// `context` (`GET /contexts/{id}/schema`, #380, turns that into a
    /// 404). Outer `None` means no such `context`.
    ///
    /// The common case is already resolved without touching disk: boot
    /// and every cold-load already ran `load_schema` (ADR 0009 §5.2's
    /// consistency check) into [`EntryInner::schema`], and a
    /// `schema_digest` of `None` — set only by `put_schema` below, under
    /// this same lock — never means anything but "no schema", unless a
    /// writer's family moved past what this entry was read from. A
    /// digest recorded but not yet checked against its bytes LOCALLY
    /// (a replica mid-hydration, or a rename's freshly registered
    /// entry — see `EntryInner::schema`'s own doc) also falls through to the
    /// slow path, which reuses `ensure_hot` rather than calling
    /// `schema::load_schema` directly: `ensure_hot` is the one place
    /// that also runs the hydrator, so a replica whose family has not
    /// been fetched yet resolves correctly here too, not just a purely
    /// local rename. Heavier than strictly needed (it loads the full
    /// graph image to get there), but `GET /schema` is an infrequent
    /// management call, not a retrieval hot path.
    pub fn schema_of(
        &self,
        id: &str,
    ) -> Option<Result<Option<Arc<schema::InstalledSchema>>, String>> {
        let entry = self.lookup_id(id)?;
        {
            let inner = entry.read_unless_deleted()?;
            let hydrator = self.0.hydrator.as_ref();
            let may_have_gained_one =
                hydrator.is_some_and(|hydrator| hydrator.awaits_the_registry(&entry.id));
            if inner.schema.is_some() || (inner.schema_digest.is_none() && !may_have_gained_one) {
                return Some(Ok(inner.schema.clone()));
            }
        }
        self.load_schema_of(&entry)
    }

    pub fn schema_to_judge_by(
        &self,
        id: &str,
    ) -> Option<Result<Option<Arc<schema::InstalledSchema>>, String>> {
        let hydrator = self.0.hydrator.as_ref();
        if !hydrator.is_some_and(|hydrator| hydrator.may_still_move(id)) {
            return self.schema_of(id);
        }
        self.load_schema_of(&*self.lookup_id(id)?)
    }

    fn load_schema_of(
        &self,
        entry: &Entry,
    ) -> Option<Result<Option<Arc<schema::InstalledSchema>>, String>> {
        let outcome = {
            let mut guard = entry.lock_unless_deleted()?;
            let inner = &mut *guard;
            if let Err(error) = ensure_hot(
                &self.0.data_dir,
                &entry.id,
                inner,
                &self.0.metrics,
                self.0.hydrator.as_deref(),
            ) {
                return Some(Err(error));
            }
            self.recount_entry(inner);
            Ok(inner.schema.clone())
        };
        self.enforce_budget(&entry.id);
        Some(outcome)
    }

    /// ADR 0009 §6.3's one gate for the reserved `schema:type` label:
    /// "an installed schema document exists," never "mode != off." An
    /// operator who installs a schema but leaves it in `off` while
    /// drafting types has already committed to the reserved label
    /// meaning something — `off` only means "don't enforce domain/range
    /// yet," not "pretend the label is ordinary." `Some(SCHEMA_TYPE_LABEL)`
    /// whenever this `context` has ever had a schema installed, in any
    /// mode; `None` only for a `context` that never installed one (or an
    /// unknown/deleted name). A schema recorded but currently unreadable
    /// (`schema_of`'s `Err` arm) maps CONSERVATIVELY to "hidden" — per
    /// [`schema`]'s own module doc, every trouble case there is a hard
    /// refusal, never a silent fallback, and this helper must not be the
    /// one place that quietly un-reserves the label because a read
    /// failed.
    ///
    /// ⚠ Never call this from inside a [`AppState::read_context`]
    /// closure: the slow path (through [`AppState::schema_of`]) takes
    /// this entry's write lock, while `read_context` already holds its
    /// read lock for the whole closure — parking_lot's `RwLock` is
    /// neither reentrant nor reader-preferring, so that ordering
    /// deadlocks. Resolve the hidden label first, then pass the
    /// `Option<&str>` into the closure.
    pub fn hidden_label(&self, id: &str) -> Option<&'static str> {
        match self.schema_to_judge_by(id)? {
            Ok(Some(_)) => Some(schema::SCHEMA_TYPE_LABEL),
            Ok(None) => None,
            Err(_) => Some(schema::SCHEMA_TYPE_LABEL),
        }
    }

    /// [`Self::hidden_label`] as the exclusion slice a `read_context`
    /// call site actually wants (issue #622 finding 4) — off the async
    /// worker, since [`Self::hidden_label`]'s own doc requires it to
    /// run before, never inside, a `read_context` closure. Bundles the
    /// `block_in_place` + `.into_iter().collect()` idiom five HTTP
    /// handlers each wrote out by hand.
    pub fn excluded_hidden_label(&self, id: &str) -> Vec<&'static str> {
        tokio::task::block_in_place(|| self.hidden_label(id))
            .into_iter()
            .collect()
    }

    /// ADR 0009 §6.3 guard 2's `add_label_alias` bullet: the pre-flight
    /// an alias-creating write consults before it runs, mirroring
    /// `predicted_alias_rejection`'s own read-only-prediction shape —
    /// including that shape's own known race: this check and the
    /// write it precedes take two SEPARATE lock acquisitions, not one
    /// held across both, so a `PUT /schema` install landing in the
    /// gap between them is not caught here. That gap is not new to
    /// this guard — `apply_batch` already runs
    /// `predicted_alias_rejection` and its subsequent `add_aliases`/
    /// `add_associations` the same two-lock-acquisitions way, and ADR
    /// 0009 §7.3 explicitly declines to make the write path atomic
    /// against concurrent mutation ("that is #187's scope"). Closing
    /// it here would mean re-running this check under `add_aliases`'
    /// own write lock, which — because `Context` has no schema
    /// knowledge (§7.3's own reasoning for keeping the check a layer
    /// up) — reaches into every other `add_aliases`/`logged_write`
    /// caller too; deferred as the same kind of cross-cutting
    /// atomicity work #187 already owns, not attempted piecemeal here.
    /// Only meaningful once [`AppState::hidden_label`] says a schema
    /// exists — a schema-free `context`'s `schema:type` stays an ordinary
    /// label (guard 1), so nothing here refuses anything for it.
    /// Deliberately does not chase a multi-hop alias chain: once a
    /// schema exists, no *live* alias can ever resolve to the reserved
    /// label (this guard and `PUT /schema`'s migration-boundary check
    /// both stand in its way going forward), so a direct value
    /// comparison against `labels` is the whole check.
    pub fn reserved_alias_conflict(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
    ) -> Option<String> {
        self.hidden_label(name)?;
        schema::reserved_aliases(
            labels
                .iter()
                .map(|(alias, canonical)| (alias.as_str(), canonical.as_str())),
        )
        .next()
        .map(str::to_string)
    }

    /// `PUT /contexts/{id}/schema` (#380): installs `installed` as
    /// `name`'s schema document, replacing whatever was there wholesale
    /// — there is no delta form, so a retry after a failure below is
    /// always safe regardless of which side of it the previous attempt
    /// reached (ADR 0009 §5.2). Does exactly what `bump_config_revision`
    /// already does for `dice_floor`, plus `invalidate_cache_identity`:
    /// a schema mutation can change what `query`'s future type filter
    /// (§12.3) returns, so a retrieval-cache key minted before this call
    /// must not keep answering with the old constraints.
    ///
    /// Outer `None` means no such `context`. `Ok` carries the installed
    /// document back (including when the call was a no-op — see below)
    /// so the handler can answer `GET`-shaped without a second lookup.
    pub fn put_schema(
        &self,
        id: &str,
        installed: schema::InstalledSchema,
    ) -> Option<Result<schema::SchemaDocument, PutSchemaError>> {
        let entry = self.lookup_id(id)?;
        let outcome = {
            let mut guard = entry.lock_unless_deleted()?;
            let inner = &mut *guard;
            // Unconditional, unlike `update_meta`'s `pinned`-gated load:
            // the migration-boundary guard just below needs the LIVE
            // label-alias table, which only a hot context has, on every
            // call — aliases can be added between one `PUT` and the
            // next, so a resolution cached from an earlier call would
            // miss one created since.
            if let Err(error) = ensure_hot(
                &self.0.data_dir,
                &entry.id,
                inner,
                &self.0.metrics,
                self.0.hydrator.as_deref(),
            ) {
                self.recount_entry(inner);
                return Some(Err(PutSchemaError::Load(error)));
            }
            self.recount_entry(inner);
            // ADR 0009 §6.3 guard 2's install-time bullet: an
            // already-persisted `label_alias` resolving to the reserved
            // type label. Guard 2's other two bullets — refusing
            // `add_label_alias`/a batch's own `batch.labels` from ever
            // CREATING such an alias once a schema exists — are
            // `AppState::reserved_alias_conflict` (the aliases handler)
            // and `schema_issues`' `SchemaCheck::reserved` (a future
            // write entrance, S4/S5) respectively; neither existed
            // before this schema's own document did, so this call site
            // is the one place a violating alias predating them could
            // still slip through, and it stays on every `PUT` (not only
            // the off-to-installed transition) for exactly that reason.
            if let Some(alias) = schema::reserved_aliases(hot_context(inner).label_aliases()).next()
            {
                return Some(Err(PutSchemaError::ReservedAlias(alias.to_string())));
            }
            let bytes = match schema::document_bytes(installed.document()) {
                Ok(bytes) => bytes,
                Err(error) => return Some(Err(PutSchemaError::Io(error))),
            };
            let digest = crate::sha256::sha256_hex(&bytes);
            // A PUT that changes nothing bumps nothing — the same
            // idempotent-update discipline `update_meta` keeps for a
            // no-op PATCH — so a retried or duplicate `PUT` of the same
            // document never churns the retrieval cache.
            if inner.schema.is_some() && inner.schema_digest.as_deref() == Some(digest.as_str()) {
                self.write_sidecar(&entry, inner)
                    .map(|()| installed.document().clone())
                    .map_err(PutSchemaError::Io)
            } else if let Err(error) = self.record_unshipped_write() {
                Err(PutSchemaError::Io(error))
            } else {
                self.replace_schema(&entry, inner, installed, &bytes, digest)
            }
        };
        self.enforce_budget(&entry.id);
        Some(outcome)
    }

    fn replace_schema(
        &self,
        entry: &Entry,
        inner: &mut EntryInner,
        installed: schema::InstalledSchema,
        bytes: &[u8],
        digest: String,
    ) -> Result<schema::SchemaDocument, PutSchemaError> {
        let dir = &self.0.data_dir;
        let previous_digest = inner.schema_digest.clone();
        let schema_file = schema_path(dir, &entry.id);
        let previous_bytes = match fs::read(&schema_file) {
            Ok(previous_bytes) => Ok(Some(previous_bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.kind()),
        };
        inner.config_revision += 1;
        inner.schema_digest = Some(digest.clone());
        // Revision-then-content (ADR 0009 §5.2): this write
        // lands BEFORE the schema file's own `write_atomic`
        // below, both under this entry's write lock, so a
        // crash between the two always fails toward extra
        // invalidation (revision advanced, content unchanged)
        // rather than a served mismatch (content changed,
        // revision stale).
        if let Err(error) = self.write_sidecar(entry, inner) {
            inner.config_revision -= 1;
            inner.schema_digest = previous_digest.clone();
            if self.restore_published_sidecar(entry, inner, &error) {
                return Err(PutSchemaError::Io(error));
            }
            inner.config_revision += 1;
            inner.schema_digest = Some(digest.clone());
        }
        let error = match schema::write_schema_bytes(dir, &entry.id, bytes) {
            Ok(()) => return Ok(install_schema(entry, inner, installed)),
            Err(error) => error,
        };
        inner.config_revision -= 1;
        inner.schema_digest = previous_digest;
        let published = crate::storage::is_published_unsynced(&error);
        let previous_file_stands = !published
            || restored_or_warn(
                &entry.id,
                "schema file",
                match &previous_bytes {
                    Ok(Some(previous_bytes)) => {
                        schema::write_schema_bytes(dir, &entry.id, previous_bytes)
                    }
                    Ok(None) => remove_persisted_file(&schema_file),
                    Err(unreadable) => Err(io::Error::from(*unreadable)),
                },
            );
        // Best-effort restore of the sidecar to the
        // pre-PUT digest; if this ALSO fails and the
        // new schema file is not in place either, the
        // next boot's digest check (§5.2) refuses
        // rather than silently serving the
        // mismatch — the same fail-closed posture
        // `load_schema` already enforces, not a new
        // mechanism this call adds.
        let previous_sidecar_stands = previous_file_stands && self.restore_sidecar(entry, inner);
        if previous_sidecar_stands || !published {
            return Err(PutSchemaError::Io(error));
        }
        let new_file_kept = match previous_file_stands {
            true => schema::write_schema_bytes(dir, &entry.id, bytes),
            false => crate::storage::resync_published(&schema_file),
        };
        match new_file_kept {
            Err(rewrite)
                if previous_file_stands && !crate::storage::is_published_unsynced(&rewrite) =>
            {
                restored_or_warn(&entry.id, "schema file", Err(rewrite));
                Err(PutSchemaError::Io(error))
            }
            new_file_kept => {
                inner.config_revision += 1;
                inner.schema_digest = Some(digest);
                let document = install_schema(entry, inner, installed);
                new_file_kept.map(|()| document).map_err(|unsynced| {
                    entry.usage_dirty.store(true, Ordering::Relaxed);
                    tracing::warn!(
                        context = %entry.id, sync_error = %unsynced,
                        "schema installed although its PUT answers with an error: the \
                         previous schema file and its digest could not both be put \
                         back, and the directory fsync failed again"
                    );
                    PutSchemaError::Io(error)
                })
            }
        }
    }
}

fn install_schema(
    entry: &Entry,
    inner: &mut EntryInner,
    installed: schema::InstalledSchema,
) -> schema::SchemaDocument {
    let document = installed.document().clone();
    inner.schema = Some(Arc::new(installed));
    inner.invalidate_cache_identity();
    // The change feed's config-side entrance
    // (#422): only a PUT that actually changed
    // the document reaches here — the idempotent
    // early return above never feeds an event.
    entry
        .changes
        .lock()
        .push(crate::registry::ChangeKind::SchemaUpdated {
            mode: document.mode.as_str().to_string(),
        });
    document
}

fn restored_or_warn(id: &str, file: &'static str, restored: io::Result<()>) -> bool {
    match restored {
        Err(error) if !crate::storage::is_published_unsynced(&error) => {
            tracing::warn!(
                context = %id, restore_error = %error,
                "{file} not restored after its write failed: the disk may hold a value \
                 the server does not serve until the next successful write of it"
            );
            false
        }
        Ok(()) | Err(_) => true,
    }
}

/// Restores `inner.meta` to `previous` after a load or persist failure
/// partway through `update_meta`. Also un-applies the floor from any
/// already-loaded `context`, matching the one place `update_meta` pushes
/// a field straight into the hot `context` instead of just the sidecar.
fn rollback_meta(inner: &mut EntryInner, previous: ContextMeta) {
    if let Slot::Hot(context) = &mut inner.slot {
        context.set_dice_floor(previous.dice_floor);
    }
    inner.meta = previous;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::test_support::{assoc_op, scratch_dir, test_id};

    /// An empty `context` name is refused at the registry boundary — the
    /// last guard against a bare `.ctx` file that `scan_data_dir` (which
    /// keys on the file stem) would never rediscover, silently orphaning
    /// every write to it. Parse and API refuse it earlier; this locks
    /// the floor beneath them.
    #[test]
    fn an_empty_context_name_is_refused_by_create() {
        let dir = scratch_dir("empty-name");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert!(matches!(
            state.create("", ContextMeta::default()),
            Err(CreateError::InvalidName)
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Every stage/commit/unlink position in `context` deletion either
    /// finishes immediately or leaves enough durable state for boot to
    /// finish it. The first index beyond the operation proves the sweep
    /// did not merely sample a few hand-picked failures.
    #[test]
    fn every_context_delete_persistence_failure_recovers_at_boot() {
        let mut exhausted = false;
        for failure in 0..64 {
            let dir = scratch_dir(&format!("delete-fault-{failure}"));
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            let stem = state.stem_of("sake").unwrap();
            state
                .add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("doc"))],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state.flush_dirty();
            state
                .create_group(
                    None,
                    "breweries",
                    String::new(),
                    BTreeSet::from([state.id_of("sake")]),
                    BTreeSet::new(),
                )
                .unwrap();

            fail_persistence_ops_after(failure);
            let outcome = state.delete(&state.id_of("sake")).unwrap();
            let past_end = clear_persistence_fault();
            drop(state);

            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            assert!(
                state.directory_entry("sake").is_none(),
                "failure at persistence step {failure} resurrected the context: {outcome:?}"
            );
            assert!(
                state
                    .group_named("breweries")
                    .unwrap()
                    .record
                    .context_ids
                    .is_empty(),
                "boot did not reconcile group membership at step {failure}"
            );
            assert!(
                !deleted_marker_path(&dir, &stem).exists(),
                "boot did not finish the marker at step {failure}"
            );
            drop(state);
            let _ = fs::remove_dir_all(&dir);

            if past_end {
                assert!(outcome.is_ok());
                exhausted = true;
                break;
            }
        }
        assert!(exhausted, "context deletion exceeded the sweep bound");
    }

    /// The old dangerous interleaving, defused by ids: a delete
    /// leaves its marker behind (partial failure), the SAME running
    /// server recreates the name — under a FRESH id, so the stale
    /// marker and the new family share nothing. The next boot resumes
    /// the old generation's deletion without touching the recreate.
    #[test]
    fn a_stale_deletion_marker_never_touches_a_recreated_namesake() {
        let dir = scratch_dir("deleted-recreate");
        let old_stem;
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            old_stem = state.stem_of("sake").unwrap();
            state.delete(&state.id_of("sake"));
            // Simulate the failure mode delete() cannot fully guard: its
            // unlink loop errored before removing the marker, so the
            // marker survives on disk while the name is free again.
            fs::write(deleted_marker_path(&dir, &old_stem), b"").unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "recreate")
                .unwrap();
            assert_ne!(
                old_stem,
                state.stem_of("sake").unwrap(),
                "a recreate mints a fresh id"
            );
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
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert!(
            !deleted_marker_path(&dir, &old_stem).exists(),
            "boot resumed and cleared the old generation's marker"
        );
        assert!(
            state.directory_entry("sake").is_some(),
            "the recreated context must survive the restart"
        );
        let count = state
            .read_context(&state.id_of("sake"), |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(count, 1, "its data must be intact");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The import-marker half of the same defusal: a marker the
    /// delete sweep could not remove names its `context` by DISPLAY
    /// name, which a recreate (under a fresh id) legitimately reuses
    /// — so the next boot's deletion resume must clear it with the
    /// rest of the old family, not blame a half-applied import on
    /// the namesake.
    #[test]
    fn a_stale_import_marker_is_cleared_by_the_deletion_resume_not_blamed_on_a_namesake() {
        let dir = scratch_dir("import-marker-recreate");
        let old_stem;
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            old_stem = state.stem_of("sake").unwrap();
            state.delete(&state.id_of("sake")).unwrap().unwrap();
            // The failure delete() cannot fully guard: its marker sweep
            // missed one (crash, held handle), so the file outlives the
            // name — together with the `.deleted` marker that promises
            // the rest of the teardown to the next boot.
            fs::write(
                import_marker_path(&dir, &old_stem, "doc-1"),
                b"{\"context\":\"sake\",\"source\":\"doc-1\"}",
            )
            .unwrap();
            fs::write(deleted_marker_path(&dir, &old_stem), b"").unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "recreate")
                .unwrap();
        }
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert!(
            import_marker_paths(&dir, &old_stem).is_empty(),
            "the deletion resume clears the old generation's import markers"
        );
        assert!(
            state.directory_entry("sake").is_some(),
            "the recreated namesake is untouched"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn a_failed_persist_does_not_leave_the_failed_change_in_memory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch_dir("meta-rollback");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        // A clean update lands on disk.
        let meta = state
            .update_meta(
                &state.id_of("sake"),
                Some("A".to_string()),
                None,
                None,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(meta.description, "A");

        // The disk goes bad: this update must be refused...
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let failed = state
            .update_meta(
                &state.id_of("sake"),
                Some("B".to_string()),
                None,
                None,
                None,
            )
            .unwrap();
        assert!(failed.is_err(), "a persist failure must surface as Err");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();

        // ...and must not have left "B" sitting in memory — a later,
        // unrelated successful update must still see and persist "A",
        // not silently resurrect the failed change.
        let meta = state
            .update_meta(&state.id_of("sake"), None, Some(true), None, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            meta.description, "A",
            "the failed update to \"B\" must not have survived in memory"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn every_latecomer_behind_a_delete_finds_the_tombstone() {
        let dir = scratch_dir("delete-tombstone");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("victim", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let stale = state.lookup_named("victim").unwrap();
        state.delete(&state.id_of("victim")).unwrap().unwrap();

        // The gate every post-lookup lock acquisition goes through:
        // a handle that predates the removal must be turned away.
        assert!(
            stale.lock_unless_deleted().is_none(),
            "the tombstone must refuse a stale handle"
        );
        // And the public write path answers NotFound rather than
        // recreating the WAL file the delete just removed.
        assert!(matches!(
            state.add_associations(
                &state.id_of("victim"),
                vec![assoc_op("幽霊", "は", "残らない", 1.0, None)],
                Deadline::unbounded(),
            ),
            Err(AccessError::NotFound)
        ));
        assert!(!wal_path(&dir, &stale.id).exists());

        let _ = fs::remove_dir_all(dir);
    }

    /// A failed create leaves nothing behind that blocks the retry —
    /// for `create_if_absent` that is its `pending_creates`
    /// reservation, which would otherwise answer every later attempt
    /// at the id with "taken" (`Ok(false)`, nothing created) until
    /// restart.
    #[test]
    fn a_failed_create_releases_the_name() {
        let dir = scratch_dir("create-release");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

        // Fail the create's own sidecar write (its fresh uuid stem
        // has no leftovers to trip over any more — the disk refusal
        // is injected instead).
        fail_persistence_ops_after(0);
        assert!(matches!(
            state.create("sake", ContextMeta::default()),
            Err(CreateError::Io(_))
        ));
        clear_persistence_fault();

        // Fault gone, the same name must create cleanly.
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        // The same for a caller-supplied id, refused after it was
        // already reserved.
        let id = test_id("restored");
        fail_persistence_ops_after(0);
        assert!(matches!(
            state.create_if_absent(&id, "restored", ContextMeta::default()),
            Err(CreateError::Io(_))
        ));
        clear_persistence_fault();
        assert!(
            matches!(
                state.create_if_absent(&id, "restored", ContextMeta::default()),
                Ok(true)
            ),
            "the failed attempt's reservation may not linger"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// A create that reports failure must leave nothing for the next
    /// boot (or a `create_if_absent` retry) to trip over. The motivating
    /// case — the image's post-rename directory fsync failing, file
    /// already in place — sits outside the fault net (`fsync_dir`), so
    /// this sweeps every stage/commit the net DOES reach: a failure
    /// after the sidecar committed used to leave that sidecar behind,
    /// the same "published, then reported failed" shape the cleanup
    /// exists for.
    #[test]
    fn a_failed_create_leaves_no_family_files_behind() {
        let family_files = |dir: &Path| -> Vec<String> {
            fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".meta.json") || name.ends_with(".ctx"))
                .collect()
        };
        let mut failed_after_the_sidecar_landed = false;
        let mut exhausted = false;
        for failure in 0..16 {
            let dir = scratch_dir(&format!("create-cleanup-{failure}"));
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

            fail_persistence_ops_after(failure);
            let outcome = state.create("sake", ContextMeta::default());
            let past_end = clear_persistence_fault();
            if past_end {
                assert!(outcome.is_ok());
                exhausted = true;
                drop(state);
                let _ = fs::remove_dir_all(&dir);
                break;
            }
            assert!(
                matches!(outcome, Err(CreateError::Io(_))),
                "failure {failure} must refuse the create"
            );
            // Stage + commit of the sidecar are the first two ops.
            failed_after_the_sidecar_landed |= failure >= 2;
            assert_eq!(
                family_files(&dir),
                Vec::<String>::new(),
                "failure {failure}: a create reported as failed left family files behind"
            );
            drop(state);
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            assert!(state.directory_entry("sake").is_none());
            drop(state);
            let _ = fs::remove_dir_all(&dir);
        }
        assert!(exhausted, "create exceeded the sweep bound");
        assert!(
            failed_after_the_sidecar_landed,
            "the sweep never failed a create after its sidecar committed"
        );
    }

    /// With the WAL off, a sidecar-only write (rename, `update_meta`,
    /// ...) between image publishes must persist the graph revision
    /// the published image reflects — not the live one, which counts
    /// writes only memory holds and that a crash right after would
    /// lose with nothing ever flooring the claim back down. With the
    /// WAL on the live value is right (the log replays those writes),
    /// and stays what is persisted.
    #[test]
    fn a_sidecar_only_write_persists_the_published_graph_revision_with_the_wal_off() {
        // By id: the test renames the context partway through.
        let write = |state: &AppState, id: &str, subject: &str| {
            state
                .add_associations(
                    id,
                    vec![assoc_op(subject, "杜氏", "高瀬", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
        };
        for wal_enabled in [false, true] {
            let dir = scratch_dir(&format!("sidecar-published-revision-{wal_enabled}"));
            let boot = || {
                AppState::boot_with(
                    dir.clone(),
                    usize::MAX,
                    None,
                    BootOptions {
                        wal_enabled,
                        ..BootOptions::default()
                    },
                )
                .unwrap()
            };
            let state = boot();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            let id = state.id_of("sake");
            let persisted = || read_meta_file(&dir, &id).revision.graph;
            // What each step must persist: the live value with the WAL
            // on, the published image's with it off.
            let expect = |live: u64, published: u64| if wal_enabled { live } else { published };

            // Unflushed since create: the image holds nothing.
            write(&state, &id, "蔵");
            state
                .update_meta(&id, Some("酒蔵".to_string()), None, None, None)
                .unwrap()
                .unwrap();
            assert_eq!(persisted(), expect(1, 0), "update_meta (wal {wal_enabled})");

            // A flush publishes the write; a later one stays unflushed.
            state.flush_dirty();
            assert_eq!(
                persisted(),
                1,
                "the flush publishes its own image's revision"
            );
            write(&state, &id, "酒");
            state.rename_context(&id, "shochu").unwrap();
            assert_eq!(persisted(), expect(2, 1), "rename (wal {wal_enabled})");

            // Across a reboot: the reloaded image is the published one,
            // and a write after it stays unpublished until the next flush.
            state.flush_dirty();
            drop(state);
            let state = boot();
            write(&state, &id, "米");
            state
                .update_meta(&id, None, None, Some(0.5), None)
                .unwrap()
                .unwrap();
            assert_eq!(persisted(), expect(3, 2), "update_meta after a reboot");

            drop(state);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// The other image publishers each re-set the published revision
    /// too — compaction (slot stays Hot), the eviction's lock-held
    /// fallback save (forced via the same `flushing` trick as
    /// `evict_entry_stays_resident_when_the_lock_held_fallback_save_fails`,
    /// slot goes Cold so the next sidecar write sees no reload), and a
    /// load that replays a log an earlier WAL-on run left behind (the
    /// replay raises the live revision past the sidecar's seed, and
    /// that log is still on disk to back it). WAL off throughout the
    /// checks, so each sidecar-only write below persists exactly the
    /// published value.
    #[test]
    fn every_image_publish_advances_the_wal_off_sidecar_revision() {
        let boot = |dir: &Path, wal_enabled: bool| {
            AppState::boot_with(
                dir.to_path_buf(),
                usize::MAX,
                None,
                BootOptions {
                    wal_enabled,
                    ..BootOptions::default()
                },
            )
            .unwrap()
        };
        let write = |state: &AppState, id: &str, subject: &str| {
            state
                .add_associations(
                    id,
                    vec![assoc_op(subject, "杜氏", "高瀬", 1.0, None)],
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
        };
        let touch_meta = |state: &AppState, id: &str, description: &str| {
            state
                .update_meta(id, Some(description.to_string()), None, None, None)
                .unwrap()
                .unwrap();
        };
        let dir = scratch_dir("every-publish-sidecar-revision");

        // Load path: a WAL-on run logs one write and stops unflushed —
        // the sidecar still says 0, the log holds the write.
        let state = boot(&dir, true);
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let id = state.id_of("sake");
        write(&state, &id, "蔵");
        drop(state);
        let persisted = || read_meta_file(&dir, &id).revision.graph;
        assert_eq!(persisted(), 0, "sanity: nothing flushed the write");
        let state = boot(&dir, false);
        // Pinning loads the image (replaying the log) under the same
        // lock as the sidecar write.
        state
            .update_meta(&id, None, Some(true), None, None)
            .unwrap()
            .unwrap();
        assert_eq!(persisted(), 1, "the replayed load is what is published");
        state
            .update_meta(&id, None, Some(false), None, None)
            .unwrap()
            .unwrap();

        // Compaction publishes the write before it.
        write(&state, &id, "酒");
        state.compact_context(&id, Deadline::unbounded()).unwrap();
        touch_meta(&state, &id, "compacted");
        assert_eq!(persisted(), 2, "compaction published the image");

        // The eviction's fallback save publishes the write before it.
        write(&state, &id, "米");
        let entry = state.lookup_named("sake").unwrap();
        entry.flushing.store(true, Ordering::Relaxed);
        let freed = state.evict_entry("sake", &entry);
        entry.flushing.store(false, Ordering::Relaxed);
        assert!(freed, "sanity: the fallback save must succeed");
        touch_meta(&state, &id, "evicted");
        assert_eq!(persisted(), 3, "the eviction save published the image");

        drop(state);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A `create_if_absent` that loses the id's claim to a create still
    /// writing its family waits for it: it answers `false` only once
    /// the winner has registered (the import batch behind it then finds
    /// the context), and creates itself if the winner failed.
    #[test]
    fn a_create_that_loses_the_claim_waits_for_the_winner_to_settle() {
        let dir = scratch_dir("create-claim-wait");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let spawn_loser = |id: &str| {
            let state = state.clone();
            let id = id.to_string();
            std::thread::spawn(move || {
                state
                    .create_if_absent(&id, "restored", ContextMeta::default())
                    .map_err(|_| "create")
            })
        };

        // The winner registers: the loser hears `false`, and the
        // context is there when it does.
        let id = test_id("won");
        let winner =
            IdReservation::claim_notifying(&state.0.pending_creates, &state.0.creates_settled, &id)
                .unwrap();
        let loser = spawn_loser(&id);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!loser.is_finished(), "the loser must wait for the winner");
        state
            .create_registered(&id, "restored", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        drop(winner);
        assert_eq!(loser.join().unwrap(), Ok(false));
        assert!(state.context_id_exists(&id));

        // The winner fails: the loser creates the context itself.
        let id = test_id("lost");
        let winner =
            IdReservation::claim_notifying(&state.0.pending_creates, &state.0.creates_settled, &id)
                .unwrap();
        let loser = spawn_loser(&id);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!loser.is_finished(), "the loser must wait for the winner");
        drop(winner);
        assert_eq!(loser.join().unwrap(), Ok(true));
        assert!(state.context_id_exists(&id));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_create_racing_a_slow_delete_lands_on_its_own_stem_untouched() {
        let dir = scratch_dir("delete-create-race");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let old_id = state.create("sake", ContextMeta::default()).unwrap();

        // Stall the delete mid-flight: it unregisters the entry, then
        // must wait for this read guard before it may touch files —
        // the window where the OLD name-keyed model had to refuse a
        // same-name create (its new generation shared the doomed
        // stem). Under minted ids the same create simply lands on a
        // fresh stem the unlink loop can never touch.
        let entry = state.lookup_named("sake").unwrap();
        let stall = entry.inner.read();
        let deleter = {
            let state = state.clone();
            let old_id = old_id.clone();
            std::thread::spawn(move || state.delete(&old_id).unwrap().unwrap())
        };
        while state.lookup_named("sake").is_some() {
            std::thread::yield_now();
        }
        let new_id = state
            .create("sake", ContextMeta::default())
            .expect("a mid-delete name is free — ids cannot collide");
        assert_ne!(new_id, old_id, "the recreate mints its own id");

        drop(stall);
        deleter.join().unwrap();
        // The delete finished AFTER the create and removed only its
        // own generation's files.
        assert!(image_path(&dir, &new_id).exists());
        assert!(!image_path(&dir, &old_id).exists());
        assert_eq!(state.stem_of("sake").unwrap(), new_id);

        let _ = fs::remove_dir_all(dir);
    }

    /// An import header or a derived id recreates a deleted id on
    /// purpose. While the delete of that id is still unlinking — here
    /// stalled after it unregistered the id, with its loop standing in
    /// as already past the image, so an image check alone reads the id
    /// as free — the recreate must refuse: written now, its fresh
    /// family would be destroyed by the rest of that unlink loop.
    #[test]
    fn a_same_id_create_refuses_while_a_delete_of_that_id_is_still_unlinking() {
        let dir = scratch_dir("delete-recreate-same-id");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = test_id("communities");
        assert!(
            state
                .create_if_absent(&id, "communities", ContextMeta::default())
                .unwrap()
        );

        let entry = state.lookup_id(&id).unwrap();
        let stall = entry.inner.read();
        let deleter = {
            let state = state.clone();
            let id = id.clone();
            std::thread::spawn(move || state.delete(&id).unwrap().unwrap())
        };
        while state.lookup_id(&id).is_some() {
            std::thread::yield_now();
        }
        fs::remove_file(image_path(&dir, &id)).unwrap();
        let refused = state.create_if_absent(&id, "communities", ContextMeta::default());
        assert!(
            matches!(
                &refused,
                Err(CreateError::Io(error)) if error.to_string().contains("still being deleted")
            ),
            "{refused:?}"
        );
        assert!(
            !state.context_id_exists(&id),
            "nothing registered under the doomed id"
        );

        drop(stall);
        deleter.join().unwrap();
        // The delete answered: the id is free, and the recreate's
        // family survives because nothing is unlinking under it.
        assert!(
            state
                .create_if_absent(&id, "communities", ContextMeta::default())
                .unwrap()
        );
        assert!(image_path(&dir, &id).exists());
        assert!(meta_path(&dir, &id).exists());
        drop(state);
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert!(
            state.context_id_exists(&id),
            "the recreate survives a restart"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// A delete whose unlinks partly failed leaves its `.deleted`
    /// marker and whatever it could not remove. A same-id recreate must
    /// not inherit any of it: the marker would have the next boot delete
    /// the recreate, the old WAL would replay into it, a schema file its
    /// sidecar records no digest for would refuse the whole boot, and
    /// an old import marker would report a tear it never had.
    #[test]
    fn a_same_id_recreate_clears_what_a_partial_delete_left_behind() {
        let dir = scratch_dir("recreate-clears-leftovers");
        let id = test_id("communities");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            assert!(
                state
                    .create_if_absent(&id, "communities", ContextMeta::default())
                    .unwrap()
            );
            state.delete(&id).unwrap().unwrap();
            fs::write(deleted_marker_path(&dir, &id), b"").unwrap();
            fs::write(hydrating_marker_path(&dir, &id), b"").unwrap();
            wal::append_batch(
                &wal_path(&dir, &id),
                1,
                &[WalOp::Associate(assoc_op("蔵", "杜氏", "高瀬", 1.0, None))],
            )
            .unwrap();
            fs::write(schema_path(&dir, &id), b"{\"stale\": true}").unwrap();
            fs::write(
                import_marker_path(&dir, &id, "doc-1"),
                format!(r#"{{"context":"{id}","source":"doc-1"}}"#),
            )
            .unwrap();

            assert!(
                state
                    .create_if_absent(&id, "communities", ContextMeta::default())
                    .unwrap(),
                "the id is free again once its delete answered"
            );
            for leftover in [
                deleted_marker_path(&dir, &id),
                hydrating_marker_path(&dir, &id),
                wal_path(&dir, &id),
                schema_path(&dir, &id),
            ] {
                assert!(!leftover.exists(), "{} survived", leftover.display());
            }
            assert!(import_marker_paths(&dir, &id).is_empty());
        }
        let state = AppState::boot(dir.clone(), usize::MAX, None)
            .expect("no stray schema file may refuse the boot");
        assert!(
            state.context_id_exists(&id),
            "the next boot must not resume the old delete over the recreate"
        );
        let count = state
            .read_context(&id, |context| context.association_count())
            .map_err(|_| "read")
            .unwrap();
        assert_eq!(count, 0, "the old generation's WAL must not replay into it");

        let _ = fs::remove_dir_all(dir);
    }

    /// Two renames of one `context` racing: A (sake → b) has swapped the
    /// name and written the sidecar, and B (b → c) tries to run whole
    /// before A moves the index. Unserialized, B found no `b` row to
    /// unindex yet and A's late move re-added one — the listing showed
    /// the `context` twice, once under a name it no longer has.
    /// `Entry::rename` makes B wait A out; the checkpoint gives B ample
    /// time to try.
    #[test]
    fn two_renames_of_one_context_leave_exactly_one_listing_row() {
        let dir = scratch_dir("rename-rename-race");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();

        type Renamer = std::thread::JoinHandle<Result<(), RenameContextError>>;
        let second: Arc<Mutex<Option<Renamer>>> = Arc::default();
        {
            let state = state.clone();
            let id = id.clone();
            let second = Arc::clone(&second);
            arm_rename_halves_checkpoint(move || {
                let (done, finished) = std::sync::mpsc::channel();
                let renamer = std::thread::spawn(move || {
                    let outcome = state.rename_context(&id, "c");
                    let _ = done.send(());
                    outcome
                });
                let _ = finished.recv_timeout(std::time::Duration::from_millis(300));
                *second.lock() = Some(renamer);
            });
        }
        state.rename_context(&id, "b").unwrap();
        let renamer = second.lock().take().expect("the checkpoint ran");
        renamer.join().unwrap().unwrap();

        let rows = state.directory();
        assert_eq!(
            rows.iter().filter(|row| row.id == id).count(),
            1,
            "one context, one listing row: {rows:?}"
        );
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].name, "c", "the later rename wins");
        drop(state);
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert_eq!(
            state.directory_entry_by_id(&id).unwrap().name,
            "c",
            "the sidecar agrees with the listing"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn dice_floor_persists_in_the_sidecar_and_reapplies_on_load() {
        let dir = scratch_dir("floor");
        // One shared informative bigram of 4+3: Dice ≈ 0.286 — misses
        // the 0.3 default, lands once the context is tuned to 0.25.
        let fuzzy_cue = "青嶺の純米";
        let lands = |state: &AppState| {
            state
                .read_context(&state.id_of("sake"), |context| {
                    context
                        .resolve(fuzzy_cue)
                        .iter()
                        .any(|hit| hit.name == "青嶺酒造")
                })
                .map_err(|_| "read")
                .unwrap()
        };
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .write_context("sake", |context| {
                    context.associate("青嶺酒造", "分類", "酒蔵", 1.0).unwrap();
                })
                .map_err(|_| "write")
                .unwrap();

            assert!(!lands(&state), "default floor must reject the cue");

            // Tuning applies to the loaded context immediately.
            state
                .update_meta(&state.id_of("sake"), None, None, Some(0.25), None)
                .unwrap()
                .unwrap();
            assert!(lands(&state), "tuned floor must admit the cue");
            // The flusher learns which contexts it persisted — that list
            // feeds the auto embedding refresh.
            assert_eq!(state.flush_dirty(), vec!["sake".to_string()]);
            assert!(state.flush_dirty().is_empty());
        }

        // A cold boot re-applies the floor from the sidecar — the image
        // itself carries no config.
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert!(lands(&state), "floor must survive the restart");
        assert_eq!(state.directory()[0].dice_floor, Some(0.25));

        let _ = fs::remove_dir_all(dir);
    }

    /// `update_meta`'s `dice_floor`/`semantic_floor` clamps
    /// (`floor.clamp(0.0, 1.0)`) have no test: every call site in the
    /// suite already passes an in-range value, so the clamp never
    /// actually clamps anything. It is also the ONLY guard on the PATCH
    /// path — `api/contexts.rs`'s create handler clamps up front, but
    /// its PATCH handler forwards `dice_floor`/`semantic_floor` raw.
    #[test]
    fn update_meta_clamps_out_of_range_floors_into_zero_to_one() {
        let dir = scratch_dir("update-meta-floor-clamp");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        state
            .update_meta(&state.id_of("sake"), None, None, Some(2.5), Some(-1.0))
            .unwrap()
            .unwrap();

        let entry = state.directory_entry("sake").unwrap();
        assert_eq!(
            entry.dice_floor,
            Some(1.0),
            "an over-range dice_floor must clamp to the ceiling"
        );
        assert_eq!(
            entry.semantic_floor,
            Some(0.0),
            "an under-range semantic_floor must clamp to the floor"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// `update_meta`'s pinned-`ensure_hot`-failure rollback
    /// (`rollback_meta` + `recount_entry`, then `Err`) has no test —
    /// the only existing rollback test targets the sibling `write_meta`
    /// failure arm instead, with its `pinned` call made AFTER
    /// permissions are restored so `ensure_hot` there always succeeds.
    /// Here a cold `context` with a corrupted image is pinned: the
    /// attempt must fail closed, `meta.pinned` must roll back to
    /// `false` (not strand the `context` pinned-but-unloadable), and the
    /// budget's `resident_estimate` must stay in sync with that
    /// rollback rather than the failed intermediate state.
    #[test]
    fn update_meta_rolls_back_pinning_when_the_forced_preload_fails() {
        let dir = scratch_dir("update-meta-pin-rollback");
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
        let entry = state.lookup_named("sake").unwrap();
        assert!(
            state.evict_entry("sake", &entry),
            "sanity: an unpinned context must evict cleanly"
        );

        let image = image_path(&dir, &state.stem_of("sake").unwrap());
        let mut bytes = fs::read(&image).unwrap();
        assert!(bytes.len() > 8, "sanity: the version byte must exist");
        bytes[8] = 0xFF;
        fs::write(&image, &bytes).unwrap();

        let error = state
            .update_meta(&state.id_of("sake"), None, Some(true), None, None)
            .expect("the context still exists")
            .expect_err("the forced preload must fail on the corrupt image");
        assert!(!error.to_string().is_empty());

        let after = state.directory_entry("sake").unwrap();
        assert!(
            !after.pinned,
            "a failed forced preload must roll `pinned` back to false, \
             not strand the context pinned yet cold and unloadable"
        );
        assert!(!after.loaded, "it must stay cold, not half-applied");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_context_changes_the_name_in_place_and_leaves_group_membership_alone() {
        let dir = scratch_dir("rename-context-happy");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create(
                "sake",
                ContextMeta {
                    pinned: true,
                    ..ContextMeta::default()
                },
            )
            .unwrap();
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("a.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .create_group(
                None,
                "drinks",
                String::new(),
                BTreeSet::from([state.id_of("sake")]),
                BTreeSet::new(),
            )
            .unwrap();
        let stem = state.stem_of("sake").unwrap();

        state
            .rename_context(&state.id_of("sake"), "shochu")
            .unwrap();

        assert!(
            state.directory_entry("sake").is_none(),
            "the old name must be gone"
        );
        let entry = state
            .directory_entry("shochu")
            .expect("the new name must answer");
        assert!(entry.pinned, "pinned carries over");
        assert!(
            entry.loaded,
            "a rename unloads nothing: the entry — hot, for a pinned context — is untouched"
        );
        assert_eq!(
            state.stem_of("shochu").unwrap(),
            stem,
            "the id — and so the file family — never moves"
        );
        assert!(
            image_path(&dir, &stem).exists(),
            "the family stays at its stem"
        );
        assert_eq!(
            state.group_named("drinks").unwrap().record.context_ids,
            BTreeSet::from([stem.clone()]),
            "members are ids (#965): a rename never touches the record, \
             and the member still names the same context"
        );
        let count = state
            .read_context(&state.id_of("shochu"), |context| {
                context.association_count()
            })
            .unwrap();
        assert_eq!(count, 1, "data is untouched");

        // Persisted, not just in memory: the sidecar is the name's one
        // durable home now.
        drop(state);
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert!(state.directory_entry("sake").is_none());
        assert!(state.directory_entry("shochu").is_some());
        assert_eq!(
            state.group_named("drinks").unwrap().record.context_ids,
            BTreeSet::from([stem.clone()])
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// A rename never touches the file family (the stem is the id),
    /// so the schema file and its recorded digest simply stay where
    /// they are — and stay CONSISTENT: the rename's own sidecar write
    /// re-records the digest it read, and the next boot's §5.2 check
    /// still passes under the new name.
    #[test]
    fn rename_context_keeps_the_schema_file_and_its_recorded_digest() {
        let dir = scratch_dir("rename-context-schema");
        let document =
            br#"{"type":"schema","mode":"off","closed_labels":false,"types":{},"relations":{}}"#;
        let digest = crate::sha256::sha256_hex(document);
        let stem;
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            stem = state.stem_of("sake").unwrap();
            state.flush_dirty();
        }
        fs::write(schema_path(&dir, &stem), document).unwrap();
        let meta_file = meta_path(&dir, &stem);
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&meta_file).unwrap()).unwrap();
        value["schema_digest"] = serde_json::json!(digest);
        fs::write(&meta_file, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

        // A fresh boot picks up the hand-planted schema (matching the
        // digest above) before renaming.
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .rename_context(&state.id_of("sake"), "shochu")
            .unwrap();

        assert_eq!(
            fs::read(schema_path(&dir, &stem)).unwrap(),
            document,
            "the schema file stays at the unchanged stem"
        );
        assert_eq!(
            read_meta_file(&dir, &stem).schema_digest.as_deref(),
            Some(digest.as_str()),
            "the rename's sidecar write must carry the digest, not drop it"
        );
        drop(state);

        // If the rename's sidecar write had dropped the digest, this
        // boot would refuse (§5.2: file present, nothing recorded).
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert!(state.directory_entry("shochu").is_some());
        drop(state);

        let _ = fs::remove_dir_all(dir);
    }

    /// `delete`'s unlink loop walks `context_files`, so the schema file
    /// — its tenth entry since #379 — must go with the rest of the
    /// family, never left as litter a reused name could later collide
    /// with (see `sweep_stale_stem_files`'s own schema-litter guard).
    #[test]
    fn delete_removes_the_schema_file_with_the_rest_of_the_family() {
        let dir = scratch_dir("delete-context-schema");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        state.flush_dirty();
        let stem = state.stem_of("sake").unwrap();
        fs::write(schema_path(&dir, &stem), b"irrelevant to this test").unwrap();

        state.delete(&state.id_of("sake")).unwrap().unwrap();

        assert!(!schema_path(&dir, &stem).exists());
        drop(state);
        let _ = fs::remove_dir_all(dir);
    }

    /// The rename's sidecar write snapshots the LIVE usage counters —
    /// including everything counted while the `context` sat Cold, which
    /// no flush has seen — so a restart right after the rename reads
    /// them back intact instead of whatever stale snapshot the last
    /// flush happened to leave.
    #[test]
    fn rename_persists_usage_counted_while_the_context_was_cold() {
        let dir = scratch_dir("rename-usage-cold");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state.note_read(&state.id_of("sake"), false);
        state.note_write(&state.id_of("sake"));

        let entry = state.lookup_named("sake").unwrap();
        assert!(state.evict_entry("sake", &entry));

        // Counted while Cold — no flush or eviction will ever see these
        // before the rename runs.
        state.note_read(&state.id_of("sake"), false);
        state.note_read(&state.id_of("sake"), true);
        state.note_write(&state.id_of("sake"));

        state.rename_context(&state.id_of("sake"), "sake2").unwrap();

        let usage = state
            .directory_entry("sake2")
            .expect("the new name must answer")
            .usage;
        assert_eq!((usage.reads, usage.empty_reads, usage.writes), (3, 1, 2));

        // No flush between the rename and this restart: the rename's
        // own sidecar write is the only place these counters could
        // have become durable.
        drop(state);
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let usage = state.directory_entry("sake2").unwrap().usage;
        assert_eq!(
            (usage.reads, usage.empty_reads, usage.writes),
            (3, 1, 2),
            "usage counted while Cold must ride the rename's sidecar write"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The rename fault sweep, under ids: every persistence step of
    /// `rename_context` either rolls the whole call back (the sidecar
    /// write — the name's one durable home — failed, so `from` still
    /// answers) or lands the rename. Group records hold member ids
    /// (#965), so there is no membership rewrite to fail: the member is
    /// the same id live, on disk, and after a reboot, whichever name
    /// the context ends up under.
    #[test]
    fn a_rename_fault_lands_the_context_under_exactly_one_name() {
        let mut exhausted = false;
        for failure in 0..64 {
            let dir = scratch_dir(&format!("rename-membership-fault-{failure}"));
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            let sake_id = state.id_of("sake");
            state
                .create_group(
                    None,
                    "drinks",
                    String::new(),
                    BTreeSet::from([sake_id.clone()]),
                    BTreeSet::new(),
                )
                .unwrap();

            fail_persistence_ops_after(failure);
            let outcome = state.rename_context(&state.id_of("sake"), "shochu");
            let past_end = clear_persistence_fault();
            let live_members = state.group_named("drinks").unwrap().record.context_ids;
            drop(state);

            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            let sake = state.directory_entry("sake");
            let shochu = state.directory_entry("shochu");
            let members = state.group_named("drinks").unwrap().record.context_ids;
            match (sake.is_some(), shochu.is_some()) {
                (true, false) => {
                    assert!(
                        outcome.is_err(),
                        "failure at persistence step {failure}: the rename must \
                         not report success while the old name still answers"
                    );
                    assert_eq!(
                        members,
                        BTreeSet::from([sake_id.clone()]),
                        "failure at persistence step {failure} ({outcome:?}): the \
                         rename never landed, so membership must be untouched"
                    );
                }
                (false, true) => {
                    assert_eq!(
                        live_members,
                        BTreeSet::from([sake_id.clone()]),
                        "failure at persistence step {failure} ({outcome:?}): a \
                         landed rename leaves the LIVE record alone"
                    );
                    assert_eq!(
                        members,
                        BTreeSet::from([sake_id.clone()]),
                        "failure at persistence step {failure} ({outcome:?}): after \
                         a reboot the member is still the same id, got {members:?}"
                    );
                }
                other => panic!(
                    "failure at persistence step {failure}: the context must \
                     land under exactly one name, not {other:?}"
                ),
            }
            drop(state);
            let _ = fs::remove_dir_all(&dir);

            if past_end {
                assert!(outcome.is_ok());
                exhausted = true;
                break;
            }
        }
        assert!(exhausted, "context rename exceeded the sweep bound");
    }

    #[test]
    fn rename_context_error_cases() {
        let dir = scratch_dir("rename-context-errors");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let sake = state.create("sake", ContextMeta::default()).unwrap();
        state.create("beer", ContextMeta::default()).unwrap();

        assert!(matches!(
            state.rename_context(
                &state.id_of("00000000-0000-4000-8000-000000000000"),
                "whatever"
            ),
            Err(RenameContextError::NotFound)
        ));
        assert!(matches!(
            state.rename_context(&sake, ""),
            Err(RenameContextError::InvalidName)
        ));
        // Names are not unique (issue #961 decision 1): renaming onto
        // a name already in use succeeds, and both contexts answer
        // under it side by side.
        state.rename_context(&sake, "beer").unwrap();
        assert!(
            state.directory_entry("beer").is_none(),
            "two claimants: unique() refuses"
        );
        assert_eq!(
            state
                .directory()
                .iter()
                .filter(|entry| entry.name == "beer")
                .count(),
            2
        );
        state.rename_context(&sake, "sake").unwrap();
        assert!(
            state.rename_context(&sake, "sake").is_ok(),
            "renaming a name to itself is a no-op, not an error"
        );
        assert!(state.directory_entry("sake").is_some());

        let _ = fs::remove_dir_all(dir);
    }

    /// The race the retired name reservations used to guard: a create
    /// of either name while a rename is stalled mid-flight. Under
    /// minted ids nothing collides — each create lands on its own
    /// stem, the rename touches only its own sidecar — so both must
    /// simply succeed, leaving duplicate display names behind (issue
    /// #961 decision 1).
    #[test]
    fn creates_racing_a_stalled_rename_land_beside_it() {
        let dir = scratch_dir("rename-create-race");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let sake = state.create("sake", ContextMeta::default()).unwrap();

        let entry = state.lookup_named("sake").unwrap();
        let stall = entry.inner.read();
        let renamer = {
            let state = state.clone();
            let sake = sake.clone();
            std::thread::spawn(move || state.rename_context(&sake, "shochu").unwrap())
        };
        state.create("sake", ContextMeta::default()).unwrap();
        state.create("shochu", ContextMeta::default()).unwrap();

        drop(stall);
        renamer.join().unwrap();
        // The renamed entry and the racing create now share "shochu".
        assert_eq!(
            state
                .directory()
                .iter()
                .filter(|entry| entry.name == "shochu")
                .count(),
            2
        );
        assert_eq!(
            state
                .directory()
                .iter()
                .filter(|entry| entry.name == "sake")
                .count(),
            1
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// A rename tombstones nothing: the entry IS the same `context`,
    /// so a handle cloned before the rename keeps working — only the
    /// old NAME stops answering.
    #[test]
    fn a_handle_from_before_a_rename_stays_valid_and_the_old_name_stops_answering() {
        let dir = scratch_dir("rename-handle-survives");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();

        let entry = state.lookup_named("sake").unwrap();
        state
            .rename_context(&state.id_of("sake"), "shochu")
            .unwrap();
        assert!(
            entry.read_unless_deleted().is_some(),
            "a rename must not tombstone the entry — it is the same context"
        );
        assert!(
            matches!(
                state.add_associations(
                    &state.id_of("sake"),
                    vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("a.md"))],
                    Deadline::unbounded(),
                ),
                Err(AccessError::NotFound)
            ),
            "the old name no longer answers"
        );
        state
            .add_associations(
                &state.id_of("shochu"),
                vec![assoc_op("蔵", "杜氏", "高瀬", 1.0, Some("a.md"))],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let _ = fs::remove_dir_all(dir);
    }

    fn valid_schema_document() -> schema::SchemaDocument {
        schema::SchemaDocument {
            record_type: schema::SchemaType::Schema,
            version: Some(crate::format::FORMAT_VERSION.to_string()),
            mode: schema::SchemaMode::Strict,
            closed_labels: false,
            types: BTreeMap::from([("Brewery".to_string(), schema::TypeDef::default())]),
            relations: BTreeMap::new(),
        }
    }

    /// The core #380 contract: a `PUT` bumps the `config` revision,
    /// persists the digest to the sidecar, echoes `schema_mode`, and
    /// re-mints `cache_identity` (ADR 0009 §5.2) — exactly what
    /// `bump_config_revision` already does for `dice_floor`, plus the
    /// identity re-mint.
    #[test]
    fn put_schema_bumps_config_revision_persists_the_digest_and_mints_a_fresh_cache_identity() {
        let dir = scratch_dir("put-schema-basic");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();

        let before_revision = state.directory_entry("sake").unwrap().revision.config;
        let before_identity = state
            .lookup_named("sake")
            .unwrap()
            .inner
            .read()
            .cache_identity;

        let installed = schema::install(valid_schema_document()).unwrap();
        let document = state
            .put_schema(&state.id_of("sake"), installed)
            .unwrap()
            .unwrap();
        assert_eq!(document.mode, schema::SchemaMode::Strict);

        let entry = state.directory_entry("sake").unwrap();
        assert_eq!(entry.revision.config, before_revision + 1);
        assert_eq!(entry.schema_mode.as_deref(), Some("strict"));

        let after_identity = state
            .lookup_named("sake")
            .unwrap()
            .inner
            .read()
            .cache_identity;
        assert_ne!(
            before_identity, after_identity,
            "a schema PUT must re-mint cache_identity so a retrieval-cache key minted \
             before it becomes unreachable (ADR 0009 §5.2)"
        );

        let sidecar = read_meta_file(&dir, &state.stem_of("sake").unwrap());
        let bytes = fs::read(schema_path(&dir, &state.stem_of("sake").unwrap())).unwrap();
        assert_eq!(
            sidecar.schema_digest.as_deref(),
            Some(crate::sha256::sha256_hex(&bytes).as_str()),
            "the recorded digest must match the bytes actually on disk"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// "A PUT that changes nothing bumps nothing" — `update_meta`'s own
    /// idempotent-update discipline, mirrored here so a retried or
    /// duplicate `PUT` of the identical document never churns the
    /// retrieval cache.
    #[test]
    fn a_repeated_put_of_the_same_document_bumps_nothing() {
        let dir = scratch_dir("put-schema-noop");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();

        let installed = schema::install(valid_schema_document()).unwrap();
        state
            .put_schema(&state.id_of("sake"), installed)
            .unwrap()
            .unwrap();
        let revision_after_first = state.directory_entry("sake").unwrap().revision.config;
        let identity_after_first = state
            .lookup_named("sake")
            .unwrap()
            .inner
            .read()
            .cache_identity;

        let installed_again = schema::install(valid_schema_document()).unwrap();
        state
            .put_schema(&state.id_of("sake"), installed_again)
            .unwrap()
            .unwrap();

        let entry = state.directory_entry("sake").unwrap();
        assert_eq!(
            entry.revision.config, revision_after_first,
            "identical content must not bump the revision"
        );
        assert_eq!(
            state
                .lookup_named("sake")
                .unwrap()
                .inner
                .read()
                .cache_identity,
            identity_after_first,
            "identical content must not re-mint cache_identity"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// ADR 0009 §6.3 guard 3's migration-boundary counterpart: an
    /// already-persisted `label_alias` resolving to the reserved type
    /// label refuses the `PUT` outright — nothing written, not even
    /// the sidecar digest.
    #[test]
    fn put_schema_refuses_when_a_persisted_label_alias_resolves_to_the_reserved_type_label() {
        let dir = scratch_dir("put-schema-reserved-alias");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        // Legal today — guard 1: `schema:type` is an ordinary label in
        // a context with no installed schema — and it interns the
        // label id `add_label_alias`'s canonical must resolve against.
        state
            .add_associations(
                &state.id_of("sake"),
                vec![assoc_op(
                    "蔵",
                    schema::SCHEMA_TYPE_LABEL,
                    "Brewery",
                    1.0,
                    Some("a.md"),
                )],
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        state
            .add_aliases(
                &state.id_of("sake"),
                &BTreeMap::new(),
                &BTreeMap::from([("種別".to_string(), schema::SCHEMA_TYPE_LABEL.to_string())]),
            )
            .unwrap()
            .unwrap();

        let installed = schema::install(valid_schema_document()).unwrap();
        let error = state
            .put_schema(&state.id_of("sake"), installed)
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&error, PutSchemaError::ReservedAlias(alias) if alias == "種別"),
            "{error:?}"
        );
        assert!(
            !schema_path(&dir, &state.stem_of("sake").unwrap()).exists(),
            "a refused PUT must not write the schema file"
        );
        assert_eq!(
            read_meta_file(&dir, &state.stem_of("sake").unwrap()).schema_digest,
            None,
            "a refused PUT must not touch the sidecar's digest"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// ADR 0009 §5.2's write order, proven rather than merely asserted
    /// in a comment: force the schema file's own write to fail right
    /// after the sidecar's `write_meta` already landed (2 persistence
    /// checkpoints — `write_meta`'s one `write_atomic` call's stage +
    /// commit — succeed, then the schema file's own stage fails). The
    /// sidecar must already be durable by the time the schema file
    /// write is even attempted, and the best-effort restore this
    /// failure triggers must bring the sidecar back to its exact
    /// pre-PUT state (the restore's own write is unfaulted, since the
    /// injector is single-shot).
    #[test]
    fn a_schema_file_write_failure_rolls_back_the_sidecar_after_the_revision_already_landed() {
        let dir = scratch_dir("put-schema-write-order");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        let before = read_meta_file(&dir, &state.stem_of("sake").unwrap());

        let installed = schema::install(valid_schema_document()).unwrap();
        fail_persistence_ops_after(2);
        let error = state
            .put_schema(&state.id_of("sake"), installed)
            .unwrap()
            .unwrap_err();
        let exhausted = clear_persistence_fault();
        assert!(!exhausted, "the fault must have fired, not merely run out");
        assert!(matches!(error, PutSchemaError::Io(_)), "{error:?}");

        assert!(
            !schema_path(&dir, &state.stem_of("sake").unwrap()).exists(),
            "the schema file must never land when its own write fails"
        );
        let after = read_meta_file(&dir, &state.stem_of("sake").unwrap());
        assert_eq!(after.schema_digest, before.schema_digest);
        assert_eq!(after.revision.config, before.revision.config);

        let entry = state.lookup_named("sake").unwrap();
        let inner = entry.inner.read();
        assert_eq!(inner.schema_digest, before.schema_digest);
        assert_eq!(inner.config_revision, before.revision.config);
        assert!(inner.schema.is_none());
        drop(inner);

        let _ = fs::remove_dir_all(&dir);
    }

    fn lenient_schema_document() -> schema::SchemaDocument {
        schema::SchemaDocument {
            mode: schema::SchemaMode::Warn,
            ..valid_schema_document()
        }
    }

    #[test]
    fn a_schema_put_failing_at_any_step_leaves_a_directory_that_boots_to_what_was_served() {
        use crate::storage::{clear_publish_sync_fault, fail_publish_syncs_after};
        type Arm = fn(u32);
        type Clear = fn() -> bool;
        let faults: [(&str, Arm, Clear); 2] = [
            ("op", fail_persistence_ops_after, clear_persistence_fault),
            ("sync", fail_publish_syncs_after, clear_publish_sync_fault),
        ];
        for (kind, arm, clear) in faults {
            for replaces_a_schema in [false, true] {
                let mut exhausted = false;
                for failure in 0..16 {
                    let dir = scratch_dir(&format!(
                        "put-schema-fault-{kind}-{replaces_a_schema}-{failure}"
                    ));
                    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
                    state.create("sake", ContextMeta::default()).unwrap();
                    let id = state.id_of("sake");
                    if replaces_a_schema {
                        let standing = schema::install(lenient_schema_document()).unwrap();
                        state.put_schema(&id, standing).unwrap().unwrap();
                    }
                    let before = state.directory_entry("sake").unwrap();

                    let installed = schema::install(valid_schema_document()).unwrap();
                    arm(failure);
                    let outcome = state.put_schema(&id, installed).unwrap();
                    let past_end = clear();
                    let live = state.directory_entry("sake").unwrap();
                    let step = format!(
                        "{kind} failure {failure}, replacing a schema: {replaces_a_schema}: \
                         {outcome:?}"
                    );
                    match &outcome {
                        Ok(_) => assert_eq!(live.schema_mode.as_deref(), Some("strict"), "{step}"),
                        Err(_) => {
                            assert_eq!(live.schema_mode, before.schema_mode, "{step}");
                            assert_eq!(live.revision.config, before.revision.config, "{step}");
                        }
                    }
                    drop(state);

                    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
                    let rebooted = state.directory_entry("sake").unwrap();
                    assert_eq!(rebooted.schema_mode, live.schema_mode, "{step}");
                    assert_eq!(rebooted.revision.config, live.revision.config, "{step}");
                    assert_eq!(
                        state
                            .schema_of(&id)
                            .unwrap()
                            .unwrap()
                            .map(|schema| schema.document().mode.as_str()),
                        live.schema_mode.as_deref(),
                        "{step}"
                    );
                    drop(state);
                    let _ = fs::remove_dir_all(&dir);

                    if past_end {
                        assert!(outcome.is_ok(), "{step}");
                        exhausted = true;
                        break;
                    }
                }
                assert!(exhausted, "schema PUT exceeded the sweep bound");
            }
        }
    }

    #[test]
    fn a_schema_put_refused_by_a_failed_directory_fsync_succeeds_when_sent_again() {
        use crate::storage::{clear_publish_sync_fault, fail_publish_syncs_after};
        let dir = scratch_dir("put-schema-unsynced-retry");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        let id = state.id_of("sake");
        let stem = state.stem_of("sake").unwrap();
        let before_revision = state.directory_entry("sake").unwrap().revision.config;

        let installed = schema::install(valid_schema_document()).unwrap();
        fail_publish_syncs_after(1);
        let outcome = state.put_schema(&id, installed).unwrap();
        assert!(
            !clear_publish_sync_fault(),
            "the schema file's sync must fail"
        );
        assert!(matches!(outcome, Err(PutSchemaError::Io(_))), "{outcome:?}");
        assert!(
            !schema_path(&dir, &stem).exists(),
            "the schema file of a refused PUT must not stay"
        );
        assert_eq!(read_meta_file(&dir, &stem).schema_digest, None);

        let retried = schema::install(valid_schema_document()).unwrap();
        state.put_schema(&id, retried).unwrap().unwrap();
        let bytes = fs::read(schema_path(&dir, &stem)).unwrap();
        assert_eq!(
            read_meta_file(&dir, &stem).schema_digest.as_deref(),
            Some(crate::sha256::sha256_hex(&bytes).as_str())
        );
        assert_eq!(
            state.directory_entry("sake").unwrap().revision.config,
            before_revision + 1
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_schema_put_over_a_directory_that_never_syncs_keeps_the_standing_schema_bytes() {
        use crate::storage::{clear_publish_sync_fault, fail_publish_syncs};
        let dir = scratch_dir("put-schema-never-syncs");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            let id = state.id_of("sake");
            let stem = state.stem_of("sake").unwrap();
            let standing = schema::install(lenient_schema_document()).unwrap();
            state.put_schema(&id, standing).unwrap().unwrap();
            let standing_bytes = fs::read(schema_path(&dir, &stem)).unwrap();
            let standing_sidecar = read_meta_file(&dir, &stem);

            let installed = schema::install(valid_schema_document()).unwrap();
            fail_publish_syncs(0, 16);
            let outcome = state.put_schema(&id, installed).unwrap();
            assert!(clear_publish_sync_fault(), "fewer than 16 syncs are tried");
            assert!(matches!(outcome, Err(PutSchemaError::Io(_))), "{outcome:?}");

            assert_eq!(fs::read(schema_path(&dir, &stem)).unwrap(), standing_bytes);
            let sidecar = read_meta_file(&dir, &stem);
            assert_eq!(sidecar.schema_digest, standing_sidecar.schema_digest);
            assert_eq!(sidecar.revision.config, standing_sidecar.revision.config);
            assert_eq!(
                state
                    .directory_entry("sake")
                    .unwrap()
                    .schema_mode
                    .as_deref(),
                Some("warn")
            );
        }
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert_eq!(
            state
                .directory_entry("sake")
                .unwrap()
                .schema_mode
                .as_deref(),
            Some("warn")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_schema_put_whose_restore_fails_leaves_a_directory_that_boots_to_what_was_served() {
        use crate::storage::{clear_publish_sync_fault, fail_publish_syncs_after};
        for replaces_a_schema in [false, true] {
            let mut exhausted = false;
            for failure in 4..16 {
                let dir = scratch_dir(&format!(
                    "put-schema-restore-fault-{replaces_a_schema}-{failure}"
                ));
                let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
                state.create("sake", ContextMeta::default()).unwrap();
                let id = state.id_of("sake");
                if replaces_a_schema {
                    let standing = schema::install(lenient_schema_document()).unwrap();
                    state.put_schema(&id, standing).unwrap().unwrap();
                }
                let before = state.directory_entry("sake").unwrap();

                let installed = schema::install(valid_schema_document()).unwrap();
                fail_publish_syncs_after(1);
                fail_persistence_ops_after(failure);
                let outcome = state.put_schema(&id, installed).unwrap();
                assert!(
                    !clear_publish_sync_fault(),
                    "the schema file's sync must fail"
                );
                let past_end = clear_persistence_fault();
                let step = format!(
                    "restore failure {failure}, replacing a schema: {replaces_a_schema}: \
                     {outcome:?}"
                );
                if outcome.is_ok() {
                    let installed = state.directory_entry("sake").unwrap();
                    assert_eq!(installed.schema_mode.as_deref(), Some("strict"), "{step}");
                    assert_eq!(
                        installed.revision.config,
                        before.revision.config + 1,
                        "{step}"
                    );
                }

                state
                    .update_meta(&id, Some("junmai".to_string()), None, None, None)
                    .unwrap()
                    .unwrap();
                let live = state.directory_entry("sake").unwrap();
                assert_eq!(
                    state
                        .schema_of(&id)
                        .unwrap()
                        .unwrap()
                        .map(|schema| schema.document().mode.as_str()),
                    live.schema_mode.as_deref(),
                    "{step}"
                );
                drop(state);

                let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
                let rebooted = state.directory_entry("sake").unwrap();
                assert_eq!(rebooted.schema_mode, live.schema_mode, "{step}");
                assert_eq!(rebooted.revision.config, live.revision.config, "{step}");
                drop(state);
                let _ = fs::remove_dir_all(&dir);

                if past_end {
                    exhausted = true;
                    break;
                }
            }
            assert!(exhausted, "the restore exceeded the sweep bound");
        }
    }

    #[test]
    fn a_schema_put_that_can_neither_be_undone_nor_finished_keeps_serving_the_standing_schema() {
        use crate::storage::{
            clear_publish_sync_fault, fail_persistence_ops, fail_publish_syncs_after,
        };
        let dir = scratch_dir("put-schema-neither-undone-nor-finished");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        let id = state.id_of("sake");
        let standing = schema::install(lenient_schema_document()).unwrap();
        state.put_schema(&id, standing).unwrap().unwrap();
        let standing_bytes = fs::read(schema_path(&dir, &id)).unwrap();
        let before = state.directory_entry("sake").unwrap();
        let sidecar_before = read_meta_file(&dir, &id);

        let refused = schema::install(valid_schema_document()).unwrap();
        fail_publish_syncs_after(1);
        fail_persistence_ops(7, 2);
        let outcome = state.put_schema(&id, refused).unwrap();
        assert!(!clear_publish_sync_fault());
        assert!(!clear_persistence_fault());
        assert_eq!(fs::read(schema_path(&dir, &id)).unwrap(), standing_bytes);
        assert_ne!(
            read_meta_file(&dir, &id).schema_digest,
            sidecar_before.schema_digest,
            "the sidecar must stay as the refused PUT wrote it"
        );

        assert!(matches!(outcome, Err(PutSchemaError::Io(_))), "{outcome:?}");
        let live = state.directory_entry("sake").unwrap();
        assert_eq!(live.schema_mode.as_deref(), Some("warn"));
        assert_eq!(live.revision.config, before.revision.config);

        state.persist_usage();
        drop(state);
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let rebooted = state.directory_entry("sake").unwrap();
        assert_eq!(rebooted.schema_mode.as_deref(), Some("warn"));
        assert_eq!(rebooted.revision.config, before.revision.config);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_schema_put_sent_again_after_its_file_stayed_unsynced_syncs_before_it_succeeds() {
        use crate::storage::{
            clear_publish_sync_fault, fail_publish_syncs, fail_publish_syncs_after,
        };
        let mut kept_the_new_schema = false;
        for failure in 0..16 {
            let dir = scratch_dir(&format!("put-schema-unsynced-noop-{failure}"));
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            let id = state.id_of("sake");
            let put = || {
                state
                    .put_schema(&id, schema::install(valid_schema_document()).unwrap())
                    .unwrap()
            };

            fail_publish_syncs(1, 2);
            fail_persistence_ops_after(failure);
            let refused = put();
            clear_publish_sync_fault();
            let past_end = clear_persistence_fault();
            let kept = state.directory_entry("sake").unwrap();
            if refused.is_err() && kept.schema_mode.is_some() {
                kept_the_new_schema = true;

                fail_publish_syncs_after(0);
                let unsynced_again = put();
                assert!(
                    !clear_publish_sync_fault(),
                    "failure {failure}: a PUT of the kept schema must sync the directory"
                );
                assert!(
                    matches!(unsynced_again, Err(PutSchemaError::Io(_))),
                    "failure {failure}: {unsynced_again:?}"
                );

                put().unwrap();
                assert_eq!(
                    state.directory_entry("sake").unwrap().revision.config,
                    kept.revision.config,
                    "failure {failure}"
                );
            }
            drop(state);

            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            assert_eq!(
                state.directory_entry("sake").unwrap().schema_mode,
                kept.schema_mode,
                "failure {failure}"
            );
            drop(state);
            let _ = fs::remove_dir_all(&dir);
            if past_end {
                break;
            }
        }
        assert!(
            kept_the_new_schema,
            "no step of the restore left the new schema in effect with an error"
        );
    }

    #[test]
    fn a_published_sidecar_that_cannot_be_put_back_is_written_again_by_the_stop_or_the_same_value()
    {
        use crate::storage::{clear_publish_sync_fault, fail_publish_syncs_after};
        type Change = fn(&AppState, &str) -> bool;
        type Heal = fn(&AppState, &str);
        let changes: [(&str, Change, Heal); 2] = [
            (
                "rename",
                |state, id| state.rename_context(id, "shochu").is_ok(),
                |state, id| state.rename_context(id, &state.name_of_stem(id)).unwrap(),
            ),
            (
                "update",
                |state, id| {
                    state
                        .update_meta(id, Some("junmai".to_string()), None, None, None)
                        .unwrap()
                        .is_ok()
                },
                |state, id| {
                    state
                        .update_meta(id, None, None, None, None)
                        .unwrap()
                        .map(|_| ())
                        .unwrap()
                },
            ),
        ];
        for (kind, change, send_the_served_value) in changes {
            for heals_at_the_stop in [true, false] {
                let mut disk_kept_the_refused_value = false;
                for failure in 0..16 {
                    let dir = scratch_dir(&format!(
                        "sidecar-restore-fails-{kind}-{heals_at_the_stop}-{failure}"
                    ));
                    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
                    state.create("sake", ContextMeta::default()).unwrap();
                    let id = state.id_of("sake");

                    fail_publish_syncs_after(0);
                    fail_persistence_ops_after(failure);
                    let changed = change(&state, &id);
                    clear_publish_sync_fault();
                    let past_end = clear_persistence_fault();
                    let live = state.directory_entry(&state.name_of_stem(&id)).unwrap();
                    let on_disk = read_meta_file(&dir, &id);
                    disk_kept_the_refused_value |= !changed
                        && (on_disk.name.as_deref() != Some(live.name.as_str())
                            || on_disk.meta.description != live.description);
                    match heals_at_the_stop {
                        true => state.persist_usage(),
                        false => send_the_served_value(&state, &id),
                    }
                    drop(state);

                    let step = format!("{kind} failure {failure}, stop: {heals_at_the_stop}");
                    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
                    let rebooted = state.directory_entry(&state.name_of_stem(&id)).unwrap();
                    assert_eq!(rebooted.name, live.name, "{step}");
                    assert_eq!(rebooted.description, live.description, "{step}");
                    drop(state);
                    let _ = fs::remove_dir_all(&dir);
                    if past_end {
                        break;
                    }
                }
                assert!(
                    disk_kept_the_refused_value,
                    "{kind}: no step left the refused value on disk"
                );
            }
        }
    }

    #[test]
    fn a_schema_put_whose_published_sidecar_cannot_be_put_back_goes_on_to_install_the_schema() {
        use crate::storage::{clear_publish_sync_fault, fail_publish_syncs_after};
        let mut went_on = false;
        for failure in 0..16 {
            let dir = scratch_dir(&format!("put-schema-sidecar-restore-fails-{failure}"));
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            let id = state.id_of("sake");

            fail_publish_syncs_after(0);
            fail_persistence_ops_after(failure);
            let outcome = state
                .put_schema(&id, schema::install(valid_schema_document()).unwrap())
                .unwrap();
            let unsynced = !clear_publish_sync_fault();
            let past_end = clear_persistence_fault();
            let live = state.directory_entry("sake").unwrap();
            assert_eq!(
                live.schema_mode.is_some(),
                outcome.is_ok(),
                "failure {failure}: {outcome:?}"
            );
            went_on |= unsynced && !past_end && outcome.is_ok();
            drop(state);

            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            let rebooted = state.directory_entry("sake").unwrap();
            assert_eq!(rebooted.schema_mode, live.schema_mode, "failure {failure}");
            assert_eq!(
                rebooted.revision.config, live.revision.config,
                "failure {failure}"
            );
            drop(state);
            let _ = fs::remove_dir_all(&dir);
            if past_end {
                break;
            }
        }
        assert!(
            went_on,
            "no failed restore of the sidecar led to an installed schema"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_schema_put_that_cannot_put_an_unreadable_schema_file_back_syncs_and_keeps_the_new_one() {
        use crate::storage::{clear_publish_sync_fault, fail_publish_syncs_after};
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch_dir("put-schema-unreadable-file-unsynced");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            let id = state.id_of("sake");
            let standing = schema::install(lenient_schema_document()).unwrap();
            state.put_schema(&id, standing).unwrap().unwrap();
            let schema_file = schema_path(&dir, &state.stem_of("sake").unwrap());
            fs::set_permissions(&schema_file, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&schema_file).is_ok() {
                let _ = fs::remove_dir_all(&dir);
                return;
            }

            let installed = schema::install(valid_schema_document()).unwrap();
            fail_publish_syncs_after(1);
            let outcome = state.put_schema(&id, installed).unwrap();
            assert!(
                !clear_publish_sync_fault(),
                "the schema file's sync must fail"
            );
            assert!(outcome.is_ok(), "{outcome:?}");
            assert_eq!(
                state
                    .directory_entry("sake")
                    .unwrap()
                    .schema_mode
                    .as_deref(),
                Some("strict")
            );
        }
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert_eq!(
            state
                .directory_entry("sake")
                .unwrap()
                .schema_mode
                .as_deref(),
            Some("strict")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_schema_put_replaces_a_schema_file_that_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch_dir("put-schema-unreadable-file");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        let id = state.id_of("sake");
        let standing = schema::install(lenient_schema_document()).unwrap();
        state.put_schema(&id, standing).unwrap().unwrap();
        let schema_file = schema_path(&dir, &state.stem_of("sake").unwrap());
        fs::set_permissions(&schema_file, fs::Permissions::from_mode(0o000)).unwrap();

        let installed = schema::install(valid_schema_document()).unwrap();
        state.put_schema(&id, installed).unwrap().unwrap();
        assert_eq!(
            state
                .directory_entry("sake")
                .unwrap()
                .schema_mode
                .as_deref(),
            Some("strict")
        );
        assert!(fs::read(&schema_file).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rename_refused_by_a_failed_directory_fsync_keeps_the_previous_name() {
        use crate::storage::{clear_publish_sync_fault, fail_publish_syncs_after};
        let dir = scratch_dir("rename-sidecar-unsynced");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            let id = state.id_of("sake");

            fail_publish_syncs_after(0);
            let outcome = state.rename_context(&id, "shochu");
            assert!(!clear_publish_sync_fault(), "the sidecar's sync must fail");
            assert!(
                matches!(outcome, Err(RenameContextError::Io(_))),
                "{outcome:?}"
            );
            assert!(state.directory_entry("sake").is_some());
            assert!(state.directory_entry("shochu").is_none());
            assert_eq!(
                read_meta_file(&dir, &id).name.as_deref(),
                Some("sake"),
                "the sidecar must hold the name the server serves"
            );
        }
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        assert!(state.directory_entry("sake").is_some());
        assert!(state.directory_entry("shochu").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_meta_update_refused_by_a_failed_directory_fsync_keeps_the_previous_meta() {
        use crate::storage::{clear_publish_sync_fault, fail_publish_syncs_after};
        let dir = scratch_dir("update-meta-sidecar-unsynced");
        let live = {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state.create("sake", ContextMeta::default()).unwrap();
            let before = state.directory_entry("sake").unwrap();

            fail_publish_syncs_after(0);
            let outcome = state
                .update_meta(
                    &state.id_of("sake"),
                    Some("junmai".to_string()),
                    None,
                    Some(0.5),
                    None,
                )
                .unwrap();
            assert!(!clear_publish_sync_fault(), "the sidecar's sync must fail");
            assert!(outcome.is_err(), "{outcome:?}");

            let live = state.directory_entry("sake").unwrap();
            assert_eq!(live.description, before.description);
            assert_eq!(live.dice_floor, before.dice_floor);
            assert_eq!(live.revision.config, before.revision.config);
            live
        };
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let rebooted = state.directory_entry("sake").unwrap();
        assert_eq!(rebooted.description, live.description);
        assert_eq!(rebooted.dice_floor, live.dice_floor);
        assert_eq!(rebooted.revision.config, live.revision.config);
        let _ = fs::remove_dir_all(&dir);
    }

    /// `schema_of`'s two direct cases: a schema-free `context` answers
    /// `Ok(None)` without touching disk, and a missing `context` answers
    /// the outer `None` — both without a `PUT` ever having run.
    #[test]
    fn schema_of_reports_a_schema_free_context_and_a_missing_one() {
        let dir = scratch_dir("schema-of-absent");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();

        assert!(
            state
                .schema_of(&state.id_of("sake"))
                .unwrap()
                .unwrap()
                .is_none(),
            "a fresh context has no schema"
        );
        assert!(state.schema_of(&state.id_of("nope")).is_none());
        assert!(
            state
                .put_schema(
                    &state.id_of("nope"),
                    schema::install(valid_schema_document()).unwrap()
                )
                .is_none(),
            "a PUT against a context that never existed must answer the outer None, \
             not a PutSchemaError"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// `lookup` — the first step of both `schema_of` and `put_schema` —
    /// already answers `None` for a name `delete` has removed from the
    /// registry, so both report the outer `None` for a deleted `context`
    /// exactly like a never-created one, without either method needing
    /// its own tombstone-detection logic beyond the shared
    /// `read_unless_deleted`/`lock_unless_deleted` gate every other
    /// post-lookup operation in this file already goes through.
    #[test]
    fn schema_of_and_put_schema_report_the_outer_none_for_a_deleted_context() {
        let dir = scratch_dir("schema-of-deleted");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        state.delete(&state.id_of("sake")).unwrap().unwrap();

        assert!(state.schema_of(&state.id_of("sake")).is_none());
        assert!(
            state
                .put_schema(
                    &state.id_of("sake"),
                    schema::install(valid_schema_document()).unwrap()
                )
                .is_none()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// `hidden_label`'s `Err` arm (`Err(_) => Some(SCHEMA_TYPE_LABEL)`)
    /// has no test — `hidden_label` is never called from any test in
    /// the suite. The digest-recorded-but-schema-unresolved state a
    /// rename used to produce is now the replica registration's (a
    /// family registered from its meta alone, `cold_from_meta` with
    /// `schema: None`); construct it directly — drop the resident
    /// schema by hand — and a corrupted image then makes the
    /// `ensure_hot` inside `schema_of` fail, so `schema_of` itself
    /// returns `Err`. `hidden_label` must fail CLOSED on that —
    /// report hidden, the same as a schema actually present — rather
    /// than let a resolution failure silently unhide a schema-gated
    /// `context`.
    #[test]
    fn hidden_label_fails_closed_when_schema_resolution_errors() {
        let dir = scratch_dir("hidden-label-schema-err");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state.create("sake", ContextMeta::default()).unwrap();
        let installed = schema::install(valid_schema_document()).unwrap();
        state
            .put_schema(&state.id_of("sake"), installed)
            .unwrap()
            .unwrap();
        state
            .rename_context(&state.id_of("sake"), "shochu")
            .unwrap();
        {
            let entry = state.lookup_named("shochu").unwrap();
            let mut inner = entry.inner.write();
            inner.slot = Slot::Cold;
            inner.schema = None;
        }
        assert!(
            state
                .lookup_named("shochu")
                .unwrap()
                .inner
                .read()
                .schema
                .is_none(),
            "sanity: the digest must be recorded while the schema is unresolved"
        );

        let image = image_path(&dir, &state.stem_of("shochu").unwrap());
        let mut bytes = fs::read(&image).unwrap();
        assert!(bytes.len() > 8, "sanity: the version byte must exist");
        bytes[8] = 0xFF;
        fs::write(&image, &bytes).unwrap();

        assert!(
            matches!(state.schema_of(&state.id_of("shochu")), Some(Err(_))),
            "sanity: the corrupt image must make schema_of itself fail"
        );
        assert_eq!(
            state.hidden_label(&state.id_of("shochu")),
            Some(schema::SCHEMA_TYPE_LABEL),
            "a schema-resolution failure must report hidden, not \
             silently unhide a schema-gated context"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// A delete that cannot clear the `context`'s import marker reports
    /// the failure — the marker survives beside the tombstone and boot
    /// must get the chance to finish the job.
    #[test]
    fn a_delete_that_cannot_clear_its_import_marker_reports_it() {
        let dir = scratch_dir("delete-stuck-marker");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let marker = dir.join(format!(
            "{}.batch.{}",
            state.stem_of("sake").unwrap(),
            crate::registry::paths::IMPORT_MARKER_EXTENSION
        ));
        fs::create_dir_all(&marker).unwrap();
        assert!(
            matches!(
                state.delete(&state.id_of("sake")),
                Some(Err(DeleteError::Io(_)))
            ),
            "an unremovable marker must surface through the delete"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The delete-vs-rename race the retired `pending.renames`
    /// reservation used to guard, exercised at its two seams: a
    /// rename whose entry a delete already tombstoned reports
    /// NotFound (the sidecar the delete unlinked is never rewritten),
    /// and the registry keeps no index row for either name — the
    /// reindex-after-delete guard in `rename_context`.
    #[test]
    fn a_rename_losing_to_a_delete_reports_not_found_and_leaks_no_index_row() {
        let dir = scratch_dir("delete-then-rename");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();
        let entry = state.lookup_named("sake").unwrap();

        state.delete(&id).unwrap().unwrap();
        assert!(
            matches!(
                state.rename_context(&id, "shochu"),
                Err(RenameContextError::NotFound)
            ),
            "an unregistered id must not rename"
        );
        // The narrower window: the rename resolved its entry BEFORE
        // the delete landed — the tombstone under the entry lock is
        // what stops the sidecar write.
        assert!(
            matches!(
                state.rename_entry(&entry, "shochu"),
                Err(RenameContextError::NotFound)
            ),
            "a tombstoned entry must refuse the sidecar rewrite"
        );
        {
            let registry = state.0.registry.read();
            assert!(!registry.contains_name("sake"));
            assert!(!registry.contains_name("shochu"));
        }
        assert!(!meta_path(&dir, &id).exists(), "the delete's unlink stands");

        let _ = fs::remove_dir_all(&dir);
    }

    /// A meta or schema save that fails must roll the config revision
    /// back to exactly where it stood — the served content never
    /// changed, so neither may the revision.
    #[test]
    #[cfg(unix)]
    fn a_failed_meta_or_schema_save_rolls_the_config_revision_back() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch_dir("config-rollback");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        state.flush_dirty();
        let config = state.context_revision(&state.id_of("sake")).unwrap().config;

        let lock_down = || {
            let mut perms = fs::metadata(&dir).unwrap().permissions();
            perms.set_mode(0o555);
            fs::set_permissions(&dir, perms).unwrap();
        };
        let restore = || {
            let mut perms = fs::metadata(&dir).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&dir, perms).unwrap();
        };

        lock_down();
        let outcome = state.update_meta(&state.id_of("sake"), None, None, None, Some(0.9));
        restore();
        assert!(matches!(outcome, Some(Err(_))));
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap().config,
            config,
            "a failed meta save must leave the revision untouched"
        );

        let installed = schema::install(valid_schema_document()).unwrap();
        lock_down();
        let outcome = state.put_schema(&state.id_of("sake"), installed);
        restore();
        assert!(matches!(outcome, Some(Err(_))));
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap().config,
            config,
            "a failed schema save must leave the revision untouched"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
