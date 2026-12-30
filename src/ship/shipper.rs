//! [`Shipper`]: the per-generation state machine that scans the data
//! directory each cycle and ships whatever changed, plus the fence
//! primitives ([`newest_fence`], [`fence_holder`]) it claims and
//! watches its generation against.

use super::*;
use std::io::{Read, Seek};

const PAIR_PATIENCE: Duration = Duration::from_secs(60);
const LAG_REFRESH: Duration = Duration::from_secs(1);

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

enum OwedDelete {
    File(StorePath),
    Lane { name: String, series: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Unit {
    Heartbeat,
    File(String),
    Pair(SchemaPair),
    Lane(String),
    RebuildableFile(String),
}

impl Unit {
    fn of_changed(name: &str) -> Self {
        match SchemaPair::containing(name) {
            Some(pair) => Self::Pair(pair),
            None if is_rebuildable(name) => Self::RebuildableFile(name.to_string()),
            None => Self::File(name.to_string()),
        }
    }

    fn context_stem(&self) -> Option<&str> {
        match self {
            Self::File(name) | Self::Lane(name) => Some(family_stem(name)),
            Self::Pair(pair) => Some(family_stem(&pair.sidecar)),
            Self::Heartbeat | Self::RebuildableFile(_) => None,
        }
    }

    fn retried_with(&self) -> &str {
        match self {
            Self::Heartbeat => HEARTBEAT_MARKER,
            Self::RebuildableFile(name) => name,
            Self::File(name) | Self::Lane(name) => family_stem(name),
            Self::Pair(pair) => family_stem(&pair.sidecar),
        }
    }
}

#[derive(Default)]
struct Cycle {
    shipped: bool,
    untried: VecDeque<Vec<Unit>>,
    held_stems: BTreeSet<String>,
    held_back: Vec<SchemaPair>,
    failure: Option<ShipError>,
    store_answered: bool,
    damaged_stems: BTreeSet<String>,
    retried: bool,
    refused_stem: Option<String>,
    settled_lanes: BTreeSet<String>,
}

impl Cycle {
    fn record_failure(&mut self, error: ShipError) {
        self.failure = Some(match self.failure.take() {
            Some(earlier) => earlier.join(error),
            None => error,
        });
    }

    fn hold(&mut self, unit: &Unit) {
        self.held_stems
            .extend(unit.context_stem().map(str::to_string));
    }

    fn stems_kept_as_published(&self) -> BTreeSet<&str> {
        let held = self.held_stems.iter().map(String::as_str);
        let untried = self.untried.iter().flatten();
        held.chain(untried.filter_map(Unit::context_stem)).collect()
    }
}

#[derive(Clone, Copy)]
struct UnshippedLane {
    pending_since: Option<Instant>,
    shipped_seq: u64,
    newest_seq: u64,
    last_seen_sig: FileSig,
    complete_len: u64,
    landed: Option<ManifestLane>,
}

struct LocalFile {
    sig: FileSig,
    bytes: Vec<u8>,
}

#[derive(Default, Clone)]
struct NamedObjects {
    files: BTreeSet<StorePath>,
    lanes: BTreeSet<(String, u64)>,
}

impl NamedObjects {
    fn of(manifest: &Manifest, generation_root: &StorePath) -> Self {
        Self {
            files: manifest
                .files
                .iter()
                .map(|(name, file)| file.key(generation_root, name))
                .collect(),
            lanes: manifest
                .lanes
                .iter()
                .map(|(name, lane)| (name.clone(), lane.series))
                .collect(),
        }
    }

    fn extend(&mut self, other: Self) {
        self.files.extend(other.files);
        self.lanes.extend(other.lanes);
    }
}

/// A generation this process won, and the `claim_id` it won it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WonClaim {
    pub(crate) generation: u64,
    pub(crate) id: String,
}

impl WonClaim {
    /// Whether a newer claimant has taken the bucket. One listing per
    /// dirty cycle: a successor claims exactly `our generation + 1`
    /// upward, and every claim is caused by a real claimant, so the
    /// first successor's fence is the one to watch for.
    async fn refuse_if_deposed(
        &self,
        store: &Arc<dyn ObjectStore>,
        root: &StorePath,
    ) -> Result<(), ShipError> {
        match newest_fence(store, root).await? {
            Some(newest) if newest.generation > self.generation => Err(ShipError::Fenced {
                newer_generation: newest.generation,
            }),
            _ => self.refuse_if_lost(store, root).await,
        }
    }

    async fn refuse_if_lost(
        &self,
        store: &Arc<dyn ObjectStore>,
        root: &StorePath,
    ) -> Result<(), ShipError> {
        match holds_claim(store, root, self.generation, &self.id).await? {
            true => Ok(()),
            false => Err(ShipError::ClaimLost {
                generation: self.generation,
            }),
        }
    }

    async fn put_marker(
        &self,
        store: &Arc<dyn ObjectStore>,
        root: &StorePath,
        marker: &str,
    ) -> Result<(), ShipError> {
        self.refuse_if_lost(store, root).await?;
        let key = gen_root(root, self.generation).join(marker);
        let put = store.put(&key, PutPayload::default()).await;
        put.map_err(|error| store_error("writing a liveness marker", error))?;
        Ok(())
    }
}

pub(crate) struct Shipper {
    store: Arc<dyn ObjectStore>,
    root: StorePath,
    pub(super) claim: WonClaim,
    data_dir: PathBuf,
    files: BTreeMap<String, ShippedFile>,
    lanes: BTreeMap<String, LaneState>,
    uploads: u64,
    maybe_named: NamedObjects,
    owed_deletes: VecDeque<OwedDelete>,
    pub(super) last_failed_delete: Option<Instant>,
    progress: Arc<ShipProgress>,
    pub(super) state: AppState,
    /// Present when this boot hydrated lazily from the bucket: the
    /// manifest (`complete`) must not be written while `contexts` are
    /// still only in the PREDECESSOR generation — a `complete` written
    /// early would crown a generation missing every un-hydrated
    /// family, and a restore would pick it. Until the hydrator drains,
    /// the newest complete generation stays the one this boot restored
    /// from, which really does hold everything.
    hydration: Option<Arc<crate::hydrate::Hydrator>>,
    baseline_complete: bool,
    pub(super) last_heartbeat: Option<Instant>,
    /// Set the instant `self.files`/`self.lanes` changes underneath
    /// the manifest (`complete`) — a file/lane ships, or a name
    /// retires — and cleared only once `put_manifest` actually lands.
    /// `shipped` alone (whether THIS cycle uploaded anything) is not
    /// enough: a manifest PUT can fail after everything else in the
    /// cycle succeeded, and with no other signal that it is stale, a
    /// server that goes idle right after would never retry it — the
    /// bucket's manifest would keep describing an older state (a file
    /// since retired, or a segment it never learned about) until an unrelated write came along to re-trip
    /// `shipped`.
    manifest_dirty: bool,
    manifest: Option<Manifest>,
    manifest_landed: bool,
    landed_lanes: Option<BTreeMap<String, ManifestLane>>,
    refused: VecDeque<String>,
    unshipped_lanes: BTreeMap<String, UnshippedLane>,
    held_back: Vec<SchemaPair>,
    manifest_withheld_since: Option<Instant>,
    /// Stems known not to ship, unlike those that only wait for their
    /// retry or for an unreachable store.
    unshippable_since: BTreeMap<String, Instant>,
    /// How long a first manifest waits for a sidecar and schema file that
    /// do not belong together, or for a `context` that cannot ship.
    pub(super) pair_patience: Duration,
}

impl Shipper {
    /// Claims the next generation and returns a shipper whose first
    /// cycle will run the baseline sync. Everything before the claim
    /// succeeds is refusal-shaped: a bucket that cannot even take the
    /// fence write is a bucket that cannot take data.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn claim(
        store: Arc<dyn ObjectStore>,
        root: StorePath,
        url: String,
        data_dir: PathBuf,
        progress: Arc<ShipProgress>,
        state: AppState,
        hydration: Option<Arc<crate::hydrate::Hydrator>>,
        take_over: bool,
    ) -> Result<Self, ShipError> {
        let on_disk = match read_replication_record(&data_dir) {
            Ok(record) => Some(record.unwrap_or_else(ReplicationRecord::of_no_bucket)),
            Err(error) if take_over && error.kind() == io::ErrorKind::InvalidData => {
                tracing::warn!(%error, "claiming without a usable {REPLICATION_RECORD}");
                None
            }
            Err(error) => return Err(error.into()),
        };
        // Before the first request: whatever keeps this claim from landing,
        // the next start then knows that writes were served without it.
        if let Some(record) = &on_disk
            && record.url == url
            && record
                .claimed_generation
                .max(record.hydrated_from)
                .is_some()
            && !record.has_served_unclaimed(&url)
        {
            write_replication_record(&data_dir, &record.serving_unclaimed(&url))?;
        }
        let newest = newest_fence(&store, &root)
            .await?
            .map_or(0, |f| f.generation);
        let record = match on_disk {
            Some(record) => match own_claim(&store, &root, &url, &record, newest).await? {
                OwnClaim::NotMade => Some(record),
                OwnClaim::Holds(claimed) => Some(claimed),
                OwnClaim::LeftUnverified { unseen, .. } => {
                    return Err(ShipError::Fenced {
                        newer_generation: unseen,
                    });
                }
            },
            None => None,
        };
        let claim_is_lost = match &record {
            Some(record) if record.url == url => {
                recorded_claim_is_lost(&store, &root, record).await?
            }
            _ => false,
        };
        let refuse_if_superseded = |newer_generation| match &record {
            Some(record)
                if !take_over
                    && record.url == url
                    && record.is_superseded_writer(newer_generation, claim_is_lost) =>
            {
                Err(ShipError::Fenced { newer_generation })
            }
            _ => Ok(()),
        };
        refuse_if_superseded(newest)?;
        let refuse_if_unseen =
            async |record: &ReplicationRecord, claim| match newest_unseen_generation(
                &store, &root, &url, record, claim,
            )
            .await?
            {
                Some(newer_generation) => Err(ShipError::Fenced { newer_generation }),
                None => Ok(()),
            };
        if let Some(record) = &record {
            refuse_if_unseen(record, newest + 1).await?;
        }
        let (generation, bid) = claim_next_generation(
            &store,
            &root,
            &url,
            &data_dir,
            record.as_ref(),
            newest,
            false,
            refuse_if_superseded,
        )
        .await?;
        let won = WonClaim {
            generation,
            id: bid.id.clone(),
        };
        if let Some(record) = &record {
            let verified = refuse_if_unseen(record, generation).await;
            if let Err(ShipError::Fenced { newer_generation }) = &verified {
                tracing::error!(
                    target: "taguru::audit",
                    generation,
                    unseen_generation = newer_generation,
                    "this server claimed the bucket just after another writer shipped, so \
                     neither ships now; to continue from the bucket, restart this server with \
                     --take-over, which can drop local changes the bucket lacks",
                );
            }
            verified?;
            let claimed = with_won_bid(&store, &root, &url, record, generation, bid).await?;
            write_replication_record(&data_dir, &claimed)?;
        }
        Ok(Self::of_claimed_generation(
            won, store, root, data_dir, progress, state, hydration,
        ))
    }

    pub(super) fn of_claimed_generation(
        claim: WonClaim,
        store: Arc<dyn ObjectStore>,
        root: StorePath,
        data_dir: PathBuf,
        progress: Arc<ShipProgress>,
        state: AppState,
        hydration: Option<Arc<crate::hydrate::Hydrator>>,
    ) -> Self {
        Self {
            store,
            root,
            claim,
            data_dir,
            files: BTreeMap::new(),
            lanes: BTreeMap::new(),
            uploads: 0,
            maybe_named: NamedObjects::default(),
            owed_deletes: VecDeque::new(),
            last_failed_delete: None,
            progress,
            state,
            hydration,
            baseline_complete: false,
            last_heartbeat: None,
            manifest_dirty: false,
            manifest: None,
            manifest_landed: false,
            landed_lanes: None,
            refused: VecDeque::new(),
            unshipped_lanes: BTreeMap::new(),
            held_back: Vec::new(),
            manifest_withheld_since: None,
            unshippable_since: BTreeMap::new(),
            pair_patience: PAIR_PATIENCE,
        }
    }

    /// One poll cycle: scan, and if anything changed (or a heartbeat
    /// is due), re-check the fence and ship the difference. Returns
    /// whether anything shipped. `Fenced` and `ClaimLost` are terminal —
    /// the caller stops the loop.
    pub(crate) async fn cycle(&mut self) -> Result<bool, ShipError> {
        let scan = self.scan().map_err(|error| {
            self.state.metrics().record_replication_error();
            ShipError::Local(error)
        });
        match scan {
            Ok(scan) => self.ship_scan(scan).await,
            Err(error) => {
                self.note_lag(&[], &Cycle::default());
                Err(error)
            }
        }
    }

    pub(super) fn note_lag_without_shipping(&mut self) {
        let lanes = self.scan().map(|scan| scan.lanes).unwrap_or_default();
        self.note_lag(&lanes, &Cycle::default());
    }

    pub(super) async fn ship_scan(&mut self, scan: Scan) -> Result<bool, ShipError> {
        // Under a lazy hydration the baseline is not writable yet (see
        // the `hydration` field): until the hydrator drains, only real
        // local changes make a cycle dirty.
        let dirty = (!self.baseline_complete && scan.hydration_drained)
            || !scan.changed.is_empty()
            || !scan.vanished.is_empty()
            || !scan.lanes.is_empty()
            // A manifest PUT that failed on an earlier cycle needs its
            // own retry even when THIS scan finds nothing changed —
            // otherwise an idle server (no lanes, no vanished/changed
            // names) never re-enters the block below that retries it.
            || self.manifest_dirty
            || self.deletes_due();
        let heartbeat_due = self
            .last_heartbeat
            .is_none_or(|at| at.elapsed() >= HEARTBEAT_INTERVAL);
        if !dirty && !heartbeat_due {
            self.note_lag(&scan.lanes, &Cycle::default());
            return Ok(false);
        }
        // The fence check gates UPLOADS, not local reads: an idle
        // deposed shipper discovers its deposition on its next real
        // work — a due heartbeat included, since beating past one's
        // successor would advertise a liveness the takeover already
        // ended — and never sooner, because a fenced check with
        // nothing to ship would fail-stop a server whose bucket
        // successor changes nothing about its local correctness.
        if let Err(error) = self.refuse_if_deposed().await {
            self.note_lag(&scan.lanes, &Cycle::default());
            return Err(error);
        }
        let outcome = self.upload(&scan, dirty, heartbeat_due).await;
        if self.deletes_due() {
            if let Err(error) = self.refuse_if_claim_lost().await {
                return Err(match outcome {
                    Ok(_) => error,
                    Err(earlier) => earlier.join(error),
                });
            }
            self.delete_unreferenced().await;
        }
        outcome
    }

    async fn refuse_if_deposed(&mut self) -> Result<(), ShipError> {
        let (claim, store, root) = (
            self.claim.clone(),
            Arc::clone(&self.store),
            self.root.clone(),
        );
        let check = claim.refuse_if_deposed(&store, &root);
        tokio::pin!(check);
        let outcome = loop {
            tokio::select! {
                biased;
                outcome = &mut check => break outcome,
                _ = tokio::time::sleep(LAG_REFRESH) => self.note_lag_without_shipping(),
            }
        };
        outcome.inspect_err(|error| self.count_unless_terminal(error))
    }

    async fn refuse_if_claim_lost(&self) -> Result<(), ShipError> {
        let held = self.claim.refuse_if_lost(&self.store, &self.root).await;
        held.inspect_err(|error| self.count_unless_terminal(error))
    }

    fn count_unless_terminal(&self, error: &ShipError) {
        if !matches!(
            error,
            ShipError::Fenced { .. } | ShipError::ClaimLost { .. }
        ) {
            self.state.metrics().record_replication_error();
        }
    }

    async fn upload(
        &mut self,
        scan: &Scan,
        dirty: bool,
        heartbeat_due: bool,
    ) -> Result<bool, ShipError> {
        let mut cycle = Cycle::default();
        let stopped = self
            .run_cycle(scan, dirty, heartbeat_due, &mut cycle)
            .await
            .err();
        self.note_lag(&scan.lanes, &cycle);
        if let Some(error) = stopped {
            cycle.record_failure(error);
        }
        if let Some(error) = cycle.failure {
            return Err(if self.baseline_complete {
                error
            } else {
                error.join(ShipError::Local(io::Error::other(format!(
                    "generation {} is not restorable yet",
                    self.claim.generation
                ))))
            });
        }
        let everything_shipped = cycle.held_stems.is_empty() && cycle.held_back.is_empty();
        if cycle.shipped && everything_shipped {
            self.state.metrics().record_replication_success();
        }
        Ok(cycle.shipped)
    }

    async fn run_cycle(
        &mut self,
        scan: &Scan,
        dirty: bool,
        heartbeat_due: bool,
        cycle: &mut Cycle,
    ) -> Result<(), ShipError> {
        let mut units = BTreeSet::new();
        if heartbeat_due {
            units.insert(Unit::Heartbeat);
        }
        if dirty {
            self.retire_vanished(scan, cycle);
            let vanished_pairs = scan
                .vanished
                .iter()
                .filter_map(|it| SchemaPair::containing(it));
            units.extend(vanished_pairs.map(Unit::Pair));
            units.extend(scan.changed.iter().map(|name| Unit::of_changed(name)));
            units.extend(scan.lanes.iter().cloned().map(Unit::Lane));
        }
        for unit in self.defer_refused(units, cycle) {
            self.ship_unit(unit, cycle).await?;
        }
        if dirty {
            self.publish(scan, cycle).await?;
        }
        if cycle.untried.is_empty() {
            return Ok(());
        }
        self.retry_refused(cycle).await;
        self.publish(scan, cycle).await
    }

    fn defer_refused(&mut self, units: BTreeSet<Unit>, cycle: &mut Cycle) -> Vec<Unit> {
        let mut deferred: BTreeMap<String, Vec<Unit>> = self
            .refused
            .iter()
            .map(|key| (key.clone(), Vec::new()))
            .collect();
        let mut fresh = Vec::new();
        for unit in units {
            match deferred.get_mut(unit.retried_with()) {
                Some(group) => group.push(unit),
                None => fresh.push(unit),
            }
        }
        self.refused.retain(|key| !deferred[key].is_empty());
        cycle.untried = self
            .refused
            .iter()
            .filter_map(|key| deferred.remove(key))
            .collect();
        fresh
    }

    async fn retry_refused(&mut self, cycle: &mut Cycle) {
        cycle.retried = true;
        while let Some(group) = cycle.untried.pop_front() {
            self.refused.pop_front();
            for unit in group {
                let refused_stem = unit.context_stem().map(str::to_string);
                if let Err(error) = self.ship_unit(unit, cycle).await {
                    cycle.record_failure(error);
                    cycle.refused_stem = refused_stem;
                    return;
                }
            }
        }
    }

    fn retire_vanished(&mut self, scan: &Scan, cycle: &mut Cycle) {
        for name in &scan.vanished {
            if SchemaPair::containing(name).is_none() {
                self.retire(name);
                cycle.shipped = true;
            }
        }
    }

    async fn ship_unit(&mut self, unit: Unit, cycle: &mut Cycle) -> Result<(), ShipError> {
        let outcome = match &unit {
            Unit::Heartbeat => self.beat().await.map(|()| false),
            Unit::File(name) | Unit::RebuildableFile(name) => self.ship_published(name).await,
            Unit::Pair(pair) => self.ship_schema_pair(pair).await.inspect(|&shipped| {
                if !shipped {
                    cycle.held_back.push(pair.clone());
                }
            }),
            Unit::Lane(name) => self
                .ship_lane(name, cycle)
                .await
                .map_err(|error| error.about(name)),
        };
        let error = match outcome {
            Ok(shipped) => {
                cycle.shipped |= shipped;
                cycle.store_answered |= shipped || unit == Unit::Heartbeat;
                return Ok(());
            }
            Err(error) => error,
        };
        let is_local = matches!(error, ShipError::Local(_));
        let published_pair_stands_in = matches!(&unit, Unit::Pair(pair)
            if self.files.contains_key(&pair.sidecar)
                && self.manifest.as_ref().is_some_and(|it| it.files.contains_key(&pair.sidecar)));
        if !(is_local && published_pair_stands_in) {
            cycle.hold(&unit);
        }
        if !is_local {
            self.refused.push_back(unit.retried_with().to_string());
            return Err(error);
        }
        let vanished = matches!(&error, ShipError::Local(error) if vanished_mid_cycle(error));
        if !vanished {
            let stem = unit.context_stem().map(str::to_string);
            cycle.damaged_stems.extend(stem);
            self.state.metrics().record_replication_error();
            cycle.record_failure(error);
        }
        Ok(())
    }

    fn note_lag(&mut self, scanned: &[String], cycle: &Cycle) {
        let names: BTreeSet<String> = scanned
            .iter()
            .chain(self.lanes.keys())
            .chain(self.unshipped_lanes.keys())
            .cloned()
            .collect();
        for name in names {
            let is_held = cycle.held_stems.contains(family_stem(&name));
            let is_settled = cycle.settled_lanes.contains(&name);
            self.note_lag_of_lane(&name, is_held, is_settled);
        }
    }

    fn note_lag_of_lane(&mut self, name: &str, is_held: bool, is_settled: bool) {
        let sig = std::fs::metadata(self.data_dir.join(name)).map(|it| FileSig::of(&it));
        if sig.as_ref().is_err_and(vanished_mid_cycle) {
            self.unshipped_lanes.remove(name);
            forget_lane_metric(&self.state, name);
            return;
        }
        let is_first_look = !self.unshipped_lanes.contains_key(name);
        let caught_up = self.uploaded_and_published(name).filter(|lane| {
            let is_unchanged = lane.last_seen_sig == sig.as_ref().ok().copied();
            !is_held && (is_settled || (is_first_look && is_unchanged))
        });
        if let Some(lane) = caught_up {
            let behind = lane.local_seq.saturating_sub(lane.shipped_seq);
            note_lane_metric(&self.state, name, behind, lane.pending_since);
            self.unshipped_lanes.remove(name);
            return;
        }
        let measured = sig.and_then(|sig| self.measure_unshipped(name, sig, is_held));
        let earlier = self.unshipped_lanes.get(name).copied();
        let Some(lane) = measured.ok().or(earlier) else {
            return;
        };
        let behind = lane.newest_seq.saturating_sub(lane.shipped_seq);
        note_lane_metric(&self.state, name, behind, lane.pending_since);
        self.unshipped_lanes.insert(name.to_string(), lane);
    }

    fn uploaded_and_published(&self, name: &str) -> Option<&LaneState> {
        let landed = self.landed_lanes.as_ref().map(|it| it.get(name).copied());
        self.lanes
            .get(name)
            .filter(|lane| landed.is_none_or(|it| it == Some(lane.extent())))
    }

    fn measure_unshipped(
        &self,
        name: &str,
        sig: FileSig,
        is_held: bool,
    ) -> io::Result<UnshippedLane> {
        let landed = self.landed_lanes.as_ref().and_then(|it| it.get(name));
        let landed = landed.copied();
        let earlier = self.unshipped_lanes.get(name).copied();
        let earlier = earlier.filter(|it| it.last_seen_sig.is_same_file(sig));
        let unchanged = earlier.filter(|it| it.last_seen_sig == sig && it.landed == landed);
        if let Some(unchanged) = unchanged.filter(|_| !is_held) {
            return Ok(unchanged);
        }
        let same_landing = earlier.filter(|it| it.landed == landed);
        let resumed = same_landing
            .filter(|it| !is_held && it.complete_len > 0 && sig.has_at_least(it.complete_len));
        let start = resumed.map_or(0, |it| it.complete_len);
        let log = read_from(&self.data_dir.join(name), start)?;
        let uploaded = self.lanes.get(name);
        let earlier_shipped = same_landing.map(|it| it.shipped_seq);
        let shipped_seq = match resumed {
            Some(resumed) => resumed.shipped_seq,
            None => {
                let in_the_bucket = if self.landed_lanes.is_some() {
                    landed
                } else {
                    let uploaded = uploaded.filter(|_| !is_held).map(LaneState::extent);
                    uploaded.or_else(|| self.hydration.as_ref()?.shipped_lane(name))
                };
                let shipped = shipped_seq(in_the_bucket, &log);
                let known = shipped.into_iter().chain(earlier_shipped);
                known.min().unwrap_or(0)
            }
        };
        let newest_before_a_reset = || {
            let uploaded = uploaded
                .filter(|it| it.last_seen_sig.is_some_and(|seen| seen.is_same_file(sig)))
                .map(|it| it.local_seq);
            uploaded.max(earlier.map(|it| it.newest_seq))
        };
        let newest_seq = newest_seq(&log).or_else(newest_before_a_reset).unwrap_or(0);
        let pending_since = earlier.and_then(|it| it.pending_since);
        Ok(UnshippedLane {
            pending_since: (newest_seq > shipped_seq)
                .then(|| pending_since.unwrap_or_else(Instant::now)),
            shipped_seq,
            newest_seq,
            last_seen_sig: sig,
            complete_len: start + complete_lines_len(&log),
            landed,
        })
    }

    async fn beat(&mut self) -> Result<(), ShipError> {
        let key = gen_root(&self.root, self.claim.generation).join(HEARTBEAT_MARKER);
        self.put(&key, Vec::new()).await?;
        self.last_heartbeat = Some(Instant::now());
        Ok(())
    }

    async fn publish(&mut self, scan: &Scan, cycle: &mut Cycle) -> Result<(), ShipError> {
        let manifest_withheld = cycle.held_back.iter().any(|pair| {
            self.files.contains_key(&pair.image) && !self.files.contains_key(&pair.sidecar)
        });
        if manifest_withheld {
            self.manifest_withheld_since
                .get_or_insert_with(Instant::now);
        }
        if scan.hydration_drained
            && !cycle.held_back.is_empty()
            && cycle.held_back != self.held_back
        {
            tracing::warn!(
                sidecars = ?cycle.held_back.iter().map(|pair| &pair.sidecar).collect::<Vec<_>>(),
                manifest_withheld,
                "replication held back a context's sidecar and schema file: on disk they do \
                 not belong together (a schema update or a deletion is under way, or was \
                 interrupted); will retry"
            );
        }
        self.held_back.clone_from(&cycle.held_back);
        self.release_shipped_logs(cycle);
        self.note_unshippable(cycle);
        // The manifest (`complete`) follows every batch of uploads
        // so it always describes the bucket's current state — but
        // never before a lazy hydration has drained (the field doc
        // explains why an early `complete` would be a lie).
        // `manifest_dirty` (not just `shipped`) gates this: a PUT
        // that failed on an earlier cycle must retry here even if
        // THIS cycle uploaded nothing new — see the field's doc.
        if !scan.hydration_drained
            || manifest_withheld
            || (self.baseline_complete && !self.manifest_dirty && self.names_all_unshippable())
        {
            return Ok(());
        }
        let kept_as_published = cycle.stems_kept_as_published();
        let nothing_kept = kept_as_published.is_empty();
        let published = match &self.manifest {
            Some(manifest) => manifest.clone(),
            None if nothing_kept => Manifest::default(),
            None => {
                let waited_for_each = kept_as_published.iter().all(|stem| {
                    let since = self.unshippable_since.get(*stem);
                    since.is_some_and(|since| since.elapsed() >= self.pair_patience)
                });
                let awaits_a_retry = !cycle.untried.is_empty() && !cycle.retried;
                if awaits_a_retry || (!waited_for_each && !self.is_stopping()) {
                    return Ok(());
                }
                let carried = self.carry_over(&kept_as_published).await;
                if carried.is_err() {
                    self.unshippable_since.clear();
                } else {
                    for stem in &kept_as_published {
                        let since = self.unshippable_since.entry(stem.to_string());
                        since.or_insert_with(Instant::now);
                    }
                }
                carried?
            }
        };
        let mut manifest = self.manifest_keeping(&kept_as_published, &published);
        let named = self.manifest.as_ref().map(|it| &it.held_back);
        for stem in self.unshippable_contexts() {
            let since = named.and_then(|named| named.get(stem)).copied();
            let held_back = manifest.held_back.entry(stem.clone());
            held_back.or_insert_with(|| since.unwrap_or_else(epoch_secs));
        }
        let names_a_context = !manifest.held_back.is_empty();
        if !self.manifest_landed || self.manifest.as_ref() != Some(&manifest) {
            self.put_manifest(manifest).await?;
            cycle.shipped = true;
        }
        self.manifest_dirty = !nothing_kept || names_a_context;
        self.manifest_withheld_since = None;
        if !self.baseline_complete {
            self.baseline_complete = true;
            tracing::info!(
                target: "taguru::audit",
                generation = self.claim.generation,
                "replication baseline complete — the bucket can restore this directory",
            );
        }
        Ok(())
    }

    fn release_shipped_logs(&self, cycle: &Cycle) {
        let kept_as_published = cycle.stems_kept_as_published();
        for (name, lane) in &self.lanes {
            if lane.shipped_seq > 0 && !kept_as_published.contains(family_stem(name)) {
                self.progress
                    .note_shipped(&self.data_dir.join(name), lane.shipped_seq);
            }
        }
    }

    fn is_stopping(&self) -> bool {
        self.pair_patience.is_zero()
    }

    fn note_unshippable(&mut self, cycle: &Cycle) {
        let kept = cycle.stems_kept_as_published();
        let damaged = &cycle.damaged_stems;
        self.unshippable_since
            .retain(|stem, _| kept.contains(stem.as_str()) || damaged.contains(stem));
        let store_works = cycle.store_answered || self.is_stopping();
        let refused = cycle.refused_stem.iter().filter(|_| store_works);
        for stem in damaged.iter().chain(refused) {
            self.unshippable_since
                .entry(stem.clone())
                .or_insert_with(Instant::now);
        }
    }

    fn unshippable_contexts(&self) -> impl Iterator<Item = &String> {
        let stems = self.unshippable_since.keys();
        stems.filter(|stem| self.is_context(stem))
    }

    fn names_all_unshippable(&self) -> bool {
        self.manifest.as_ref().is_none_or(|manifest| {
            self.unshippable_contexts()
                .all(|stem| manifest.held_back.contains_key(stem))
        })
    }

    fn is_context(&self, stem: &str) -> bool {
        ["ctx", "meta.json", "wal.jsonl"]
            .iter()
            .any(|suffix| self.data_dir.join(format!("{stem}.{suffix}")).exists())
    }

    fn manifest_keeping(&self, kept_stems: &BTreeSet<&str>, published: &Manifest) -> Manifest {
        let is_kept = |stem: &str| kept_stems.contains(stem);
        let mut manifest = published.only(is_kept);
        manifest.generation = self.claim.generation;
        let shipped_files = self.files.iter();
        manifest.files.extend(
            shipped_files
                .filter(|(name, _)| !is_kept(family_stem(name)))
                .map(|(name, file)| (name.clone(), file.content)),
        );
        let shipped_lanes = self.lanes.iter();
        manifest.lanes.extend(
            shipped_lanes
                .filter(|(name, _)| !is_kept(family_stem(name)))
                .map(|(name, lane)| (name.clone(), lane.extent())),
        );
        manifest
    }

    /// Copies what the bucket last held of `stems` into this generation,
    /// each from the newest older generation that has it whole. One that a
    /// newer complete generation lacks was deleted there, or never shipped:
    /// it is left out.
    async fn carry_over(&mut self, stems: &BTreeSet<&str>) -> Result<Manifest, ShipError> {
        let store = Arc::clone(&self.store);
        let mut carried = Manifest::default();
        let mut missing = stems.clone();
        let older =
            claimed_generations_below(store.as_ref(), &self.root, self.claim.generation).await?;
        for generation in older {
            if missing.is_empty() {
                break;
            }
            let generation_root = gen_root(&self.root, generation);
            let manifest = match read_manifest(store.as_ref(), &generation_root).await {
                Ok(Some(manifest)) => manifest,
                Ok(None) => continue,
                Err(error) if is_not_whole(&error) => continue,
                Err(error) => return Err(error.into()),
            };
            for stem in missing.clone() {
                let family = manifest.only(|it| it == stem);
                if family.files.is_empty() && family.lanes.is_empty() {
                    missing.remove(stem);
                    self.warn_of_left_out(stem);
                    continue;
                }
                match self.copy_family(&generation_root, &family).await {
                    Ok(copy) => {
                        carried.files.extend(copy.files);
                        carried.lanes.extend(copy.lanes);
                        carried.held_back.extend(copy.held_back);
                        missing.remove(stem);
                        tracing::warn!(
                            stem,
                            from_generation = generation,
                            "these files cannot ship; the new generation keeps the state an \
                             older one holds, so a restore yields that state until they are \
                             repaired"
                        );
                    }
                    Err(ShipError::Io(error)) if is_not_whole(&error) => {
                        tracing::warn!(stem, generation, %error, "an older copy is not usable");
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        for stem in missing {
            self.warn_of_left_out(stem);
        }
        Ok(carried)
    }

    fn warn_of_left_out(&self, stem: &str) {
        tracing::warn!(
            stem,
            generation = self.claim.generation,
            "these files cannot ship and no older generation holds them; a restore lacks them \
             until they are repaired"
        );
    }

    async fn copy_family(
        &mut self,
        from: &StorePath,
        family: &Manifest,
    ) -> Result<Manifest, ShipError> {
        let store = Arc::clone(&self.store);
        let mut copy = Manifest {
            held_back: family.held_back.clone(),
            ..Manifest::default()
        };
        for (name, file) in &family.files {
            let fetched = fetch(store.as_ref(), &file.key(from, name)).await;
            let fetched = fetched.and_then(|bytes| {
                verify_file_bytes(name, &bytes, *file)?;
                Ok(bytes)
            });
            let bytes = match fetched {
                Ok(bytes) => bytes,
                Err(error) if is_rebuildable(name) && is_not_whole(&error) => continue,
                Err(error) => return Err(error.into()),
            };
            let content = self.upload_content(name, bytes).await?;
            // Deleted once no manifest names it any more.
            let key = self.published_key(name, content);
            self.owed_deletes.push_back(OwedDelete::File(key));
            copy.files.insert(name.clone(), content);
        }
        for (name, lane) in &family.lanes {
            let bytes = fetch_lane(store.as_ref(), from, name, *lane).await?;
            let lane = self.upload_lane_copy(name, *lane, bytes).await?;
            copy.lanes.insert(name.clone(), lane);
        }
        Ok(copy)
    }

    async fn upload_lane_copy(
        &mut self,
        name: &str,
        lane: ManifestLane,
        bytes: Vec<u8>,
    ) -> Result<ManifestLane, ShipError> {
        let after_the_live_one = self.live_series(name).map_or(0, |live| live + 1);
        let series = after_the_live_one.max(self.series_after_every_owed_one());
        self.owed_deletes.push_back(OwedDelete::Lane {
            name: name.to_string(),
            series,
        });
        if let Some(live) = self.lanes.get_mut(name) {
            *live = LaneState::fresh(series + 1);
        }
        let segments = u64::from(!bytes.is_empty());
        if segments > 0 {
            let key = lane_prefix(&gen_root(&self.root, self.claim.generation), name)
                .join(segment_name(series, 0));
            self.put(&key, bytes).await?;
        }
        Ok(ManifestLane {
            series,
            segments,
            ..lane
        })
    }

    /// Uploads the manifest under the `complete` key: the state a
    /// restore of this generation yields, and (on its first write) the
    /// marker that makes the generation restorable at all.
    async fn put_manifest(&mut self, manifest: Manifest) -> Result<(), ShipError> {
        let generation_root = gen_root(&self.root, self.claim.generation);
        let named = NamedObjects::of(&manifest, &generation_root);
        self.maybe_named.extend(named.clone());
        let bytes = serde_json::to_vec(&manifest).expect("no unserializable field");
        let lanes = manifest.lanes.clone();
        self.manifest = Some(manifest);
        self.manifest_landed = false;
        self.manifest_dirty = true;
        self.refuse_if_claim_lost().await?;
        self.put(&generation_root.join(COMPLETE_MARKER), bytes)
            .await?;
        self.manifest_landed = true;
        self.landed_lanes = Some(lanes);
        self.maybe_named = named;
        Ok(())
    }

    /// Reads the directory once and buckets every entry. Log lanes are
    /// listed every dirty cycle (their tail decides itself whether
    /// anything is new); published files only when their signature
    /// moved; names that vanished since the last scan are retired.
    pub(super) fn scan(&self) -> io::Result<Scan> {
        let mut scan = Scan {
            hydration_drained: self.hydration.as_ref().is_none_or(|h| h.drained()),
            ..Scan::default()
        };
        let mut seen = BTreeSet::new();
        for entry in std::fs::read_dir(&self.data_dir)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                // A non-UTF-8 name was not written by this server;
                // skip it rather than guess an object key for it.
                continue;
            };
            let sig = match entry.metadata() {
                Ok(metadata) if metadata.is_file() => Some(FileSig::of(&metadata)),
                Ok(_) => continue,
                // Vanished between readdir and stat — the next cycle
                // sees the settled state.
                Err(error) if vanished_mid_cycle(&error) => continue,
                Err(_) => None,
            };
            match classify(&name) {
                EntryKind::Skip => {}
                EntryKind::LogLane => {
                    seen.insert(name.clone());
                    scan.lanes.push(name);
                }
                EntryKind::Published => {
                    seen.insert(name.clone());
                    let shipped_sig = self.files.get(&name).map(|file| file.sig);
                    if sig.is_none() || shipped_sig != sig {
                        scan.changed.push(name);
                    }
                }
            }
        }
        scan.vanished = self
            .files
            .keys()
            .chain(self.lanes.keys())
            .filter(|name| !seen.contains(*name))
            .cloned()
            .collect();
        Ok(scan)
    }

    /// Uploads one published file whole. The read races publication by
    /// design: the signature and the bytes come from ONE opened inode,
    /// so they always describe the same complete published version — if
    /// a newer rename lands mid-read, the next cycle's signature check
    /// ships that one too.
    async fn ship_published(&mut self, name: &str) -> Result<bool, ShipError> {
        let local = self
            .read_published(name)
            .map_err(|error| ShipError::Local(error).about(name))?;
        let shipped = self.upload_published(name, local).await?;
        self.record_published(name, shipped);
        Ok(true)
    }

    async fn ship_schema_pair(&mut self, pair: &SchemaPair) -> Result<bool, ShipError> {
        let already_shipped = self.files.contains_key(&pair.sidecar);
        let read = |name| {
            self.read_published_if_present(name)
                .map_err(|error| ShipError::Local(error).about(name))
        };
        let sidecar = read(&pair.sidecar)?;
        let schema = read(&pair.schema)?;
        let recorded_digest = sidecar
            .as_ref()
            .and_then(|file| crate::registry::schema_digest_in(&file.bytes));
        let digest = schema
            .as_ref()
            .map(|file| crate::sha256::sha256_hex(&file.bytes));
        let sidecar_is_missing = sidecar.is_none() && self.files.contains_key(&pair.image);
        if recorded_digest != digest || sidecar_is_missing {
            if already_shipped || !self.waited_long_enough_for_pairs() {
                return Ok(false);
            }
            tracing::warn!(
                sidecar = pair.sidecar,
                "shipping a sidecar and schema file that still do not belong together, so that \
                 the other contexts stay restorable; a server refuses to start on the restored \
                 directory until these two files are repaired"
            );
        }

        let mut uploaded = Vec::new();
        let mut vanished = Vec::new();
        for (name, local) in [(&pair.sidecar, sidecar), (&pair.schema, schema)] {
            let recorded_sig = self.files.get(name).map(|file| file.sig);
            match local {
                None if recorded_sig.is_some() => vanished.push(name),
                Some(local) if recorded_sig != Some(local.sig) => {
                    match self.upload_published(name, local).await {
                        Ok(shipped) => uploaded.push((name, shipped)),
                        Err(error) => {
                            for (name, shipped) in uploaded {
                                self.owe_file_delete(name, shipped);
                            }
                            return Err(error);
                        }
                    }
                }
                _ => {}
            }
        }
        for (name, shipped) in uploaded {
            self.record_published(name, shipped);
        }
        for name in vanished {
            self.retire(name);
        }
        Ok(true)
    }

    fn waited_long_enough_for_pairs(&self) -> bool {
        let waited = self
            .manifest_withheld_since
            .map_or(Duration::ZERO, |since| since.elapsed());
        waited >= self.pair_patience
    }

    fn read_published(&self, name: &str) -> io::Result<LocalFile> {
        let mut file = std::fs::File::open(self.data_dir.join(name))?;
        let sig = FileSig::of(&file.metadata()?);
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(LocalFile { sig, bytes })
    }

    fn read_published_if_present(&self, name: &str) -> io::Result<Option<LocalFile>> {
        match self.read_published(name) {
            Ok(local) => Ok(Some(local)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn upload_published(
        &mut self,
        name: &str,
        LocalFile { sig, bytes }: LocalFile,
    ) -> Result<ShippedFile, ShipError> {
        let content = self.upload_content(name, bytes).await?;
        Ok(ShippedFile { sig, content })
    }

    async fn upload_content(
        &mut self,
        name: &str,
        bytes: Vec<u8>,
    ) -> Result<ManifestFile, ShipError> {
        let content = ManifestFile {
            upload: Some(self.uploads),
            ..ManifestFile::of(&bytes)
        };
        self.uploads += 1;
        let key = self.published_key(name, content);
        if let Err(error) = self.put(&key, bytes).await {
            if error.may_have_landed() {
                self.owed_deletes.push_back(OwedDelete::File(key));
            }
            return Err(error.about(name));
        }
        Ok(content)
    }

    fn record_published(&mut self, name: &str, shipped: ShippedFile) {
        if let Some(previous) = self.files.insert(name.to_string(), shipped) {
            self.owe_file_delete(name, previous);
        }
        self.manifest_dirty = true;
    }

    fn published_key(&self, name: &str, content: ManifestFile) -> StorePath {
        content.key(&gen_root(&self.root, self.claim.generation), name)
    }

    fn owe_file_delete(&mut self, name: &str, file: ShippedFile) {
        let key = self.published_key(name, file.content);
        self.owed_deletes.push_back(OwedDelete::File(key));
    }

    fn retire(&mut self, name: &str) {
        if let Some(lane) = self.lanes.remove(name) {
            self.owed_deletes.push_back(OwedDelete::Lane {
                name: name.to_string(),
                series: lane.series,
            });
            self.progress.forget(&self.data_dir.join(name));
            forget_lane_metric(&self.state, name);
        } else if let Some(file) = self.files.remove(name) {
            self.owe_file_delete(name, file);
        }
        self.manifest_dirty = true;
    }

    fn owe_unrecorded_lane_delete(&mut self, name: &str, series: u64) {
        let retiring_covers_it = self.lanes.contains_key(name);
        if !retiring_covers_it {
            self.owed_deletes.push_back(OwedDelete::Lane {
                name: name.to_string(),
                series,
            });
        }
    }

    fn series_after_every_owed_one(&self) -> u64 {
        let owed = self.owed_deletes.iter().filter_map(|owed| match owed {
            OwedDelete::Lane { series, .. } => Some(series + 1),
            OwedDelete::File(_) => None,
        });
        owed.max().unwrap_or(0)
    }

    fn live_series(&self, lane_name: &str) -> Option<u64> {
        self.lanes.get(lane_name).map(|lane| lane.series)
    }

    fn is_deletable(&self, owed: &OwedDelete) -> bool {
        match owed {
            OwedDelete::File(key) => !self.maybe_named.files.contains(key),
            OwedDelete::Lane { name, .. } => {
                let live = self.live_series(name);
                !self
                    .maybe_named
                    .lanes
                    .iter()
                    .any(|(named, series)| named == name && is_before(*series, live))
            }
        }
    }

    fn deletes_due(&self) -> bool {
        let may_retry = self
            .last_failed_delete
            .is_none_or(|at| at.elapsed() >= HEARTBEAT_INTERVAL);
        may_retry && self.owed_deletes.iter().any(|owed| self.is_deletable(owed))
    }

    pub(super) async fn delete_unreferenced(&mut self) {
        self.last_failed_delete = None;
        for _ in 0..self.owed_deletes.len() {
            let Some(owed) = self.owed_deletes.pop_front() else {
                return;
            };
            if !self.is_deletable(&owed) {
                self.owed_deletes.push_back(owed);
                continue;
            }
            if let Err(error) = self.delete(&owed).await {
                self.owed_deletes.push_back(owed);
                self.last_failed_delete = Some(Instant::now());
                self.state.metrics().record_replication_error();
                tracing::warn!(
                    %error,
                    owed = self.owed_deletes.len(),
                    "could not delete replaced objects from the replication bucket; every \
                     change still ships, but the bucket grows until deletes succeed (does \
                     the writer have delete permission?)"
                );
                return;
            }
        }
    }

    async fn delete(&self, owed: &OwedDelete) -> Result<(), ShipError> {
        match owed {
            OwedDelete::File(key) => delete_if_present(self.store.as_ref(), key).await,
            OwedDelete::Lane { name, .. } => {
                let segments = lane_prefix(&gen_root(&self.root, self.claim.generation), name);
                let live = self.live_series(name);
                delete_series_before(self.store.as_ref(), &segments, live).await
            }
        }
    }

    /// Tails one log lane (see the module doc's correctness argument).
    /// Returns whether a segment (or a series restart) shipped. The
    /// cursor is worked on as a copy and written back only after the
    /// segment PUT succeeds: a failed upload re-reads and re-ships the
    /// same bytes next cycle under the same segment name — idempotent,
    /// since the name encodes the position.
    async fn ship_lane(&mut self, name: &str, cycle: &mut Cycle) -> Result<bool, ShipError> {
        let path = self.data_dir.join(name);
        let stat = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => return Err(ShipError::Local(error)),
        };
        let sig = FileSig::of(&stat);
        let mut lane = self
            .lanes
            .get(name)
            .cloned()
            .unwrap_or_else(|| LaneState::fresh(self.series_after_every_owed_one()));

        // An unchanged signature means the last full read already saw
        // everything this file currently has — no bytes to append, no
        // divergence — so re-reading now and re-hashing the whole
        // shipped prefix could only reproduce that same answer. Only
        // the lag metric still needs a beat every cycle
        // (`age_secs` is elapsed time, not file content), and the
        // cached `local_seq` answers that without touching the file.
        //
        // Known limitation: unlike a published file (a new version is
        // always a new inode via rename), a lane mutates IN PLACE —
        // same inode, same length possible after a rollback that
        // rewrites an identical byte count within one mtime granule.
        // On a filesystem with second-level mtime resolution (some
        // NFS/HFS+/ext3 configurations), that specific rewrite could
        // share this file's `FileSig` with the pre-rollback one and be
        // skipped for one cycle. Accepted: every target this project
        // ships to (APFS, ext4) carries sub-second mtimes, and the very
        // next append (any length change) forces a fresh signature
        // regardless.
        let shipped = if lane.last_seen_sig == Some(sig) {
            false
        } else {
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => return Err(ShipError::Local(error)),
            };

            // Is the shipped prefix still literally the file's prefix?
            let prefix_intact = lane.extent().is_prefix_of(&bytes);

            let starts_a_series = lane.shipped_offset == 0 || !prefix_intact;
            if starts_a_series && !self.ship_parent_snapshot(name).await? {
                return Ok(false);
            }
            if !prefix_intact {
                lane = LaneState::fresh(lane.series + 1);
                // The series bump alone makes the manifest stale even
                // if this cycle ends up shipping no new segment below
                // (an empty or torn-only file right after the reset).
                self.manifest_dirty = true;
            }

            // Ship only complete lines: a torn tail (crash or mid-write
            // race) becomes shippable one heal or one append later.
            let new = &bytes[lane.shipped_offset as usize..];
            let complete_end = new.iter().rposition(|&b| b == b'\n').map(|at| at + 1);
            let shipped = match complete_end {
                None => false,
                Some(complete_end) => {
                    let complete = &new[..complete_end];
                    let records = crate::wal::shippable_records(complete).map_err(|error| {
                        // Interior corruption in bytes replay would also
                        // refuse — shipping it would spread the rot to
                        // every restore. Leave the lane where it is and
                        // surface the error; the server's own next load of
                        // this context hits the same wall.
                        ShipError::Local(error)
                    })?;
                    if records.is_empty() {
                        false
                    } else {
                        let key = lane_prefix(&gen_root(&self.root, self.claim.generation), name)
                            .join(segment_name(lane.series, lane.next_seg));
                        let last_seq = records.last().expect("checked non-empty").seq;
                        if let Err(error) = self.put(&key, complete.to_vec()).await {
                            if error.may_have_landed() {
                                self.owe_unrecorded_lane_delete(name, lane.series);
                            }
                            return Err(error);
                        }
                        lane.shipped_offset += complete_end as u64;
                        lane.shipped_crc =
                            crate::crc32c::crc32c(&bytes[..lane.shipped_offset as usize]);
                        lane.shipped_seq = last_seq;
                        lane.next_seg += 1;
                        self.manifest_dirty = true;
                        true
                    }
                }
            };

            lane.local_seq = newest_seq(&bytes).unwrap_or(lane.shipped_seq);
            lane.last_seen_sig = Some(sig);
            shipped
        };

        // Lag bookkeeping, shipped or not: how far the local log's
        // newest record is beyond the shipped one, and for how long.
        update_pending_since(&mut lane);
        self.lanes.insert(name.to_string(), lane);
        cycle.settled_lanes.insert(name.to_string());
        Ok(shipped)
    }

    async fn ship_parent_snapshot(&mut self, lane_name: &str) -> Result<bool, ShipError> {
        let parent = parent_snapshot_of(lane_name).expect("lane names always carry a wal suffix");
        let image = format!("{}.ctx", lane_stem(lane_name));
        let family_landed_after_the_scan =
            !self.files.contains_key(&image) && self.data_dir.join(&image).exists();
        if family_landed_after_the_scan {
            return Ok(false);
        }
        let shipped_sig = self.files.get(&parent).map(|file| file.sig);
        match std::fs::metadata(self.data_dir.join(&parent)) {
            Ok(metadata) => {
                if shipped_sig != Some(FileSig::of(&metadata)) {
                    self.ship_published(&parent).await?;
                }
            }
            Err(error) if vanished_mid_cycle(&error) => {
                if shipped_sig.is_some() {
                    let context_was_recreated = self.data_dir.join(&image).exists();
                    if !context_was_recreated {
                        return Err(ShipError::Local(error));
                    }
                    self.retire(&parent);
                }
            }
            Err(error) => return Err(ShipError::Local(error)),
        }
        Ok(true)
    }

    async fn put(&self, key: &StorePath, bytes: Vec<u8>) -> Result<(), ShipError> {
        match self.store.put(key, PutPayload::from(bytes)).await {
            Ok(_) => {
                self.state.metrics().record_replication_upload();
                Ok(())
            }
            Err(error) => {
                self.state.metrics().record_replication_error();
                Err(store_error("uploading a replicated object", error))
            }
        }
    }

    /// Marks this generation cleanly stopped (`gen-{N}/retired`): the
    /// takeover guard reads it as "no live writer remains", so the
    /// next boot against this bucket proceeds without explicit intent.
    /// Best-effort — a miss (crash, unreachable bucket) only means the
    /// next claimant waits out [`super::naming::TAKEOVER_GRACE`] or
    /// passes `--take-over`, exactly the posture a crash should leave.
    pub(crate) async fn retire_generation(&self) {
        retire_generation(&self.store, &self.root, &self.claim).await;
    }
}

pub(crate) fn beat_until_aborted(
    store: Arc<dyn ObjectStore>,
    root: StorePath,
    claim: WonClaim,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if let Err(error) = claim.put_marker(&store, &root, HEARTBEAT_MARKER).await {
                tracing::warn!(%error, "could not refresh the replication heartbeat");
            }
            tokio::time::sleep(HEARTBEAT_INTERVAL).await;
        }
    })
}

pub(crate) async fn retire_generation(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    claim: &WonClaim,
) {
    if let Err(error) = claim.put_marker(store, root, RETIRED_MARKER).await {
        tracing::warn!(%error, "could not mark the replication generation retired");
    }
}

fn is_not_whole(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::InvalidData
    )
}

/// Whether a local fs error means that the name vanished after the
/// directory scan found it (the next scan retires it), vs. any other
/// local error.
fn vanished_mid_cycle(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

/// The newest (highest) seq among the file's complete lines, ignoring
/// integrity: this feeds the LAG metric, where an honest "how far
/// behind" matters more than validity — corrupt bytes will surface as
/// a shipping error, not a hidden zero lag — and the registry's reset
/// decision for a log that a load has already verified.
pub(crate) fn newest_seq(bytes: &[u8]) -> Option<u64> {
    seqs_of_complete_lines(bytes).next_back()
}

fn read_from(path: &FsPath, start: u64) -> io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    file.seek(io::SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn complete_lines_len(bytes: &[u8]) -> u64 {
    let end = bytes.iter().rposition(|&b| b == b'\n');
    end.map_or(0, |at| at as u64 + 1)
}

fn shipped_seq(in_the_bucket: Option<ManifestLane>, log: &[u8]) -> Option<u64> {
    let before_the_log = seqs_of_complete_lines(log)
        .next()
        .map(|oldest| oldest.saturating_sub(1));
    match in_the_bucket.filter(|lane| lane.seq > 0) {
        Some(lane) if lane.is_prefix_of(log) => Some(lane.seq),
        Some(lane) => Some(before_the_log.map_or(lane.seq, |seq| seq.min(lane.seq))),
        None => before_the_log,
    }
}

fn seqs_of_complete_lines(bytes: &[u8]) -> impl DoubleEndedIterator<Item = u64> {
    #[derive(serde::Deserialize)]
    struct SeqOnly {
        seq: u64,
    }
    let end = bytes.iter().rposition(|&b| b == b'\n').unwrap_or(0);
    bytes[..end]
        .split(|&b| b == b'\n')
        .filter_map(|line| serde_json::from_slice::<SeqOnly>(line).ok())
        .map(|record| record.seq)
}

/// Whether a lane's local log has grown past what shipped, and for how
/// long. `pub(super)` (not private) so `ship::tests` can pin the
/// `local_seq == shipped_seq` boundary directly on a `LaneState`,
/// rather than only through a full `ship_lane` cycle where the two
/// are, by construction, never observed to diverge (see `newest_seq`'s
/// call site in `ship_lane`: both values come from the SAME read of
/// `bytes`, and every error path out of that read discards this
/// call's `lane` mutations before they would ever be compared) — this
/// function's own boundary still needs pinning on its own terms, since
/// `>` vs `>=` disagree exactly there.
pub(super) fn update_pending_since(lane: &mut LaneState) {
    if lane.local_seq > lane.shipped_seq {
        lane.pending_since.get_or_insert_with(Instant::now);
    } else {
        lane.pending_since = None;
    }
}

fn note_lane_metric(state: &AppState, name: &str, behind: u64, since: Option<Instant>) {
    let age_secs = since.map_or(0, |since| since.elapsed().as_secs());
    let (context, lane_kind) = lane_metric_labels(state, name);
    state
        .metrics()
        .note_replication_lane(lane_stem(name), &context, lane_kind, behind, age_secs);
}

fn forget_lane_metric(state: &AppState, name: &str) {
    // By stem, not display name: the registry entry (and its
    // name) is usually already gone by the time the lane
    // retires, and the row's key never moved.
    let (_, lane_kind) = lane_metric_labels(state, name);
    state
        .metrics()
        .forget_replication_lane(lane_stem(name), lane_kind);
}

#[derive(Default)]
pub(super) struct Scan {
    hydration_drained: bool,
    pub(super) changed: Vec<String>,
    vanished: Vec<String>,
    lanes: Vec<String>,
}

/// The newest fence: its generation and when it was claimed, by the
/// store's own clock (`last_modified`) — the one clock every reader
/// shares, which is why the takeover guard reads it rather than the
/// fence body's writer-stamped time.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FenceInfo {
    pub(crate) generation: u64,
    pub(crate) claimed: Option<SystemTime>,
}

/// The highest generation with a fence object, scanned by listing the
/// fence prefix — names are fixed-width decimals, so the maximum is
/// the lexicographic maximum.
pub(crate) async fn newest_fence(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
) -> Result<Option<FenceInfo>, ShipError> {
    let prefix = root.clone().join(FENCE_PREFIX);
    let mut newest: Option<FenceInfo> = None;
    let mut listing = store.list(Some(&prefix));
    while let Some(meta) = listing.next().await {
        let meta = meta.map_err(|error| store_error("listing the replication fence", error))?;
        if let Some(name) = meta.location.filename()
            && let Ok(generation) = name.parse::<u64>()
            // `<` vs `<=` is unobservable here (issue #618): every
            // fence object's name is that generation's decimal key,
            // written at most once each (`claim`'s `PutMode::Create`
            // refuses a second write to the same name), so one
            // listing pass can never present the same `generation`
            // twice — `fence.generation == generation` never holds
            // mid-loop, and a mutant swapping `<=` in computes the
            // identical `newest` for every possible listing.
            && newest.is_none_or(|fence| fence.generation < generation)
        {
            newest = Some(FenceInfo {
                generation,
                claimed: Some(SystemTime::from(meta.last_modified)),
            });
        }
    }
    Ok(newest)
}

/// The holder a fence body names (`HOSTNAME#pid`, stamped at claim
/// time) — for the replica's write-refusal message and its status
/// surface. Best-effort: a missing or unreadable body leaves the
/// writer unnamed, never fails a poll.
pub(crate) async fn fence_holder(
    store: &dyn ObjectStore,
    root: &StorePath,
    generation: u64,
) -> Option<String> {
    let bytes = fetch(store, &fence_key(root, generation)).await.ok()?;
    serde_json::from_slice::<FenceBody>(&bytes)
        .ok()
        .map(|body| body.holder)
}

pub(crate) async fn landed_claim(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    record: &ReplicationRecord,
    newest_generation: u64,
) -> io::Result<Option<u64>> {
    let Some(pending) = record.pending_claim.as_ref().filter(|it| it.url == url) else {
        return Ok(None);
    };
    for generation in (pending.first_bid..=newest_generation).rev() {
        if fence_claim_id(store, root, generation).await?.as_ref() == Some(&pending.id) {
            return Ok(Some(generation));
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn claim_next_generation(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    data_dir: &FsPath,
    record: Option<&ReplicationRecord>,
    newest: u64,
    before_serving: bool,
    admit_past: impl Fn(u64) -> Result<(), ShipError>,
) -> Result<(u64, PendingClaim), ShipError> {
    let mut generation = newest + 1;
    let pending = record
        .and_then(|record| record.pending_claim.clone())
        .filter(|pending| pending.url == url)
        .map(|pending| PendingClaim {
            first_bid: pending.first_bid.min(generation),
            before_serving,
            ..pending
        })
        .unwrap_or_else(|| PendingClaim {
            url: url.to_string(),
            id: uuid::Uuid::new_v4().to_string(),
            first_bid: generation,
            before_serving,
        });
    if let Some(record) = record {
        write_replication_record(
            data_dir,
            &ReplicationRecord {
                pending_claim: Some(pending.clone()),
                ..record.clone()
            },
        )?;
    }
    loop {
        let body = FenceBody {
            generation,
            holder: format!(
                "{}#{}",
                std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown-host".into()),
                std::process::id()
            ),
            claimed_at_epoch_secs: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            claim_id: Some(pending.id.clone()),
        };
        let payload = PutPayload::from(serde_json::to_vec(&body).expect("no unserializable field"));
        let create = PutOptions::from(PutMode::Create);
        match store
            .put_opts(&fence_key(root, generation), payload, create)
            .await
        {
            Ok(_) => break,
            // Two claimants racing one generation: the loser's
            // create fails the condition and it bids one higher —
            // the loop converges because every retry is caused by
            // someone else's SUCCESSFUL claim. A create the store
            // client retried after a lost response meets its own
            // object instead: that claim is won.
            Err(object_store::Error::AlreadyExists { .. }) => {
                if fence_claim_id(store, root, generation).await?.as_ref() == Some(&pending.id) {
                    break;
                }
                admit_past(generation)?;
                generation += 1;
            }
            Err(error) => return Err(store_error("claiming the replication fence", error)),
        }
    }
    tracing::info!(
        target: "taguru::audit",
        generation,
        "replication generation claimed",
    );
    Ok((generation, pending))
}

/// What the claim a [`ReplicationRecord`] still lists as pending came to.
pub(crate) enum OwnClaim {
    /// No generation in the bucket carries it.
    NotMade,
    /// It landed, and the directory knows every generation below it. The
    /// record says so.
    Holds(ReplicationRecord),
    /// It landed as `claimed`, but another writer had completed `unseen`,
    /// which this directory neither made nor hydrated.
    LeftUnverified { claimed: u64, unseen: u64 },
}

pub(crate) async fn own_claim(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    record: &ReplicationRecord,
    newest: u64,
) -> io::Result<OwnClaim> {
    let Some(claimed) = landed_claim(store, root, url, record, newest).await? else {
        return Ok(OwnClaim::NotMade);
    };
    let unseen = newest_unseen_generation(store, root, url, record, claimed).await?;
    Ok(match (unseen, record.pending_claim.clone()) {
        (Some(unseen), _) => OwnClaim::LeftUnverified { claimed, unseen },
        (None, Some(bid)) => {
            OwnClaim::Holds(with_won_bid(store, root, url, record, claimed, bid).await?)
        }
        (None, None) => OwnClaim::NotMade,
    })
}

/// `record` after `bid` won `generation`. A lost claim before it does not
/// count as this directory's own.
pub(crate) async fn with_won_bid(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    record: &ReplicationRecord,
    generation: u64,
    bid: PendingClaim,
) -> io::Result<ReplicationRecord> {
    let won = ReplicationRecord {
        pending_claim: Some(bid),
        ..record.clone()
    }
    .with_claim(url, generation);
    let claims_since = match recorded_claim_is_lost(store, root, record).await? {
        true => Some(generation),
        false => won.claims_since,
    };
    Ok(ReplicationRecord {
        claims_since,
        ..won
    })
}

/// The newest generation below `claim` that is complete although this
/// directory neither made nor hydrated it. A directory that is a truth of
/// its own contests the bucket instead of following it: `None`.
pub(crate) async fn newest_unseen_generation(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    record: &ReplicationRecord,
    claim: u64,
) -> io::Result<Option<u64>> {
    let of_this_bucket = record.url == url;
    let follows_the_bucket = of_this_bucket && record.marks_bucket_cache();
    if !follows_the_bucket && !record.bids_before_serving(url) {
        return Ok(None);
    }
    let Some(newest) = newest_complete_generation_up_to(store, root, claim).await? else {
        return Ok(None);
    };
    if !of_this_bucket {
        return Ok((newest != claim).then_some(newest));
    }
    let claimed_since = record
        .claimed_generation
        .is_some_and(|claimed| (newest..claim).contains(&claimed));
    let hydrated_a_newer_one = record.hydration_landed && record.hydrated_from > Some(newest);
    let numbers_vouch = (claimed_since || hydrated_a_newer_one)
        && !recorded_claim_is_lost(store, root, record).await?;
    let seen = newest == claim
        || numbers_vouch
        || read_manifest(store.as_ref(), &gen_root(root, newest))
            .await?
            .is_some_and(|manifest| record.names_landed_hydration(newest, &manifest));
    Ok((!seen).then_some(newest))
}

async fn newest_complete_generation_up_to(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    last: u64,
) -> io::Result<Option<u64>> {
    match newest_complete_generation_below(store.as_ref(), root, last + 1).await {
        Ok(generation) => Ok(Some(generation)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether the bucket holds no claim, or another writer's, under the number
/// of the recorded one: it is not the bucket that claim was made on, or was
/// rolled back since. A claim recorded without its id counts as held.
pub(crate) async fn recorded_claim_is_lost(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    record: &ReplicationRecord,
) -> io::Result<bool> {
    let (Some(claimed), Some(id)) = (record.claimed_generation, &record.claim_id) else {
        return Ok(false);
    };
    Ok(!holds_claim(store, root, claimed, id).await?)
}

async fn holds_claim(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    generation: u64,
    id: &str,
) -> Result<bool, ShipError> {
    let held = fence_claim_id(store, root, generation).await?;
    Ok(held.as_deref() == Some(id))
}

async fn fence_claim_id(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    generation: u64,
) -> Result<Option<String>, ShipError> {
    let key = fence_key(root, generation);
    let body = async { store.get(&key).await?.bytes().await };
    match body.await {
        Ok(bytes) => Ok(serde_json::from_slice::<FenceBody>(&bytes)
            .ok()
            .and_then(|body| body.claim_id)),
        Err(object_store::Error::NotFound { .. }) => Ok(None),
        Err(error) => Err(store_error("reading the replication fence", error)),
    }
}

async fn delete_series_before(
    store: &dyn ObjectStore,
    segments: &StorePath,
    live_series: Option<u64>,
) -> Result<(), ShipError> {
    let first_kept = live_series.map(|series| segment_name(series, 0));
    let listed: Vec<_> = store.list(Some(segments)).collect().await;
    for meta in listed {
        let key = meta
            .map_err(|error| store_error("listing replicated segments", error))?
            .location;
        if key
            .filename()
            .is_some_and(|name| is_before(name, first_kept.as_deref()))
        {
            delete_if_present(store, &key).await?;
        }
    }
    Ok(())
}

fn is_before<T: PartialOrd>(value: T, limit: Option<T>) -> bool {
    limit.is_none_or(|limit| value < limit)
}

async fn delete_if_present(store: &dyn ObjectStore, key: &StorePath) -> Result<(), ShipError> {
    match store.delete(key).await {
        Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
        Err(error) => Err(store_error(
            "deleting an unreferenced replica object",
            error,
        )),
    }
}
