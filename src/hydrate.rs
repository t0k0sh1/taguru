//! Boot from the bucket (issue #128): with `TAGURU_REPLICATE_URL`
//! set, an empty data directory hydrates itself from the bucket's
//! newest complete generation instead of demanding a hand-restored
//! volume — the volume demotes to a CACHE of the bucket lineage, and
//! recovery becomes "start anywhere". Hydration is lazy and
//! priority-ordered: the shared files (`groups`, the grant store, every
//! `context`'s sidecar meta) land before boot so the registry can
//! enumerate and describe everything; pinned `contexts` hydrate eagerly
//! through the ordinary parallel preload; the rest hydrate on first
//! touch — or via the background fill, whichever reaches a `context`
//! first. A local file whose BYTES already match the manifest is
//! reused without a download, which is what keeps warm restarts of a
//! cache-mode volume cheap; anything stale, torn, or foreign to the
//! lineage is refetched or removed, never trusted.
//!
//! # Which boots hydrate
//!
//! Decided once, at startup, from two local facts and one bucket look:
//!
//! - The directory's [`ship::ReplicationRecord`] says whether ITS
//!   writer holds the bucket's newest generation (then local disk IS
//!   the lineage's tip), and
//!   whether the directory began life as a bucket materialization
//!   (`hydrated_from`, "cache mode" — then a newest complete generation
//!   other than the one hydrated from, or one that changed since, means
//!   the lineage moved on without us, and local files are re-verified
//!   against the manifest instead of trusted). If the bucket then no
//!   longer holds the directory's own claim, no writer that knew its data
//!   has replaced it: the start is refused unless `--take-over` gives up
//!   the local data.
//! - A directory with real data and NO cache marker never hydrates:
//!   that is the pre-#128 posture — local disk is the truth, restarting
//!   a fenced writer contests the bucket rather than submitting to it —
//!   and it stays intact for every existing deployment.
//! - An (essentially) empty directory hydrates whenever the bucket has
//!   a complete generation to offer.
//!
//! # The takeover guard
//!
//! Booting from the bucket is exactly the change that makes a
//! concurrent-writer accident PHYSICALLY possible — two writers no
//! longer need the same disk, so the volume stops being the mutex and
//! the generation claim from #127 replaces it. Claiming deposes the
//! previous writer's shipping; a misconfigured second instance must
//! not do that casually. So: when the bucket's newest generation is
//! not [retired](ship::RETIRED_MARKER) and showed life (its fence
//! claim or last [heartbeat](ship::HEARTBEAT_MARKER)) within
//! [`ship::TAKEOVER_GRACE`], a boot that is NOT that generation's own
//! writer refuses to start unless the operator states the intent —
//! `--take-over` / `TAGURU_TAKEOVER=1`. Starting a writer against a
//! bucket IS the promotion act; the guard just makes it a stated one.
//! A writer that never hydrated and finds a newer claim than its own,
//! or another writer's under its own number,
//! needs that statement even when the newer writer retired: its local
//! data would replace that writer's. A bucket it could not reach at boot
//! is asked again before the first claim.
//! A start that takes its state from the bucket claims before it serves,
//! and hydrates again if another writer shipped up to that claim. A cycle
//! that writer had already begun can still publish later. If it cannot
//! claim, a directory that found nothing to hydrate refuses to start, and
//! a hydrated one serves; its record then says that it holds writes no
//! claim covers, the shipper's later claim is refused once another writer
//! has shipped, and only `--take-over` lets a start replace those writes.
//! A replica start refuses such a directory. A restart of the bucket's
//! current writer serves first and leaves the claim to the shipper, so it
//! does not wait for the bucket's fence.
//! The guard is ergonomics, not correctness: claims race, clocks skew, and
//! none of it matters because the fence stays the only arbiter — a
//! writer that slips past the guard still deposes cleanly, loudly,
//! through the fence.
//!
//! What a takeover costs is stated here once, honestly: the deposed
//! writer's un-shipped tail (its shipping lag, plus anything a dead
//! bucket kept it from shipping) exists only on its own volume. A
//! successor hydrating elsewhere serves the lineage WITHOUT that tail.
//! Should the old writer's directory boot again, a tail that no longer
//! continues the lineage is moved to [`SET_ASIDE_LOGS`], not replayed.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use futures_util::FutureExt;
use object_store::ObjectStore;
use object_store::path::Path as StorePath;
use parking_lot::{Condvar, Mutex};

use crate::registry::{HYDRATING_MARKER_EXTENSION, hydrating_marker_path, meta_path};
use crate::ship::{self, FileSig, Manifest, ManifestFile, ManifestLane};

/// How many manifest re-reads a fetch spends arbitrating a
/// verification mismatch before calling it rot, and the pause between
/// them. Sized against the shipping cadence, not the poll interval: one
/// cycle's uploads finish well inside these rounds.
const FETCH_REFRESH_ROUNDS: usize = 4;
const FETCH_REFRESH_PAUSE: Duration = Duration::from_millis(150);

const FILL_RETRY: Duration = Duration::from_secs(30);

/// Decides, once per boot, how this data directory relates to the
/// bucket: `None` — boot from local disk exactly as before (with the
/// shipper claiming the next generation as usual); `Some` — the
/// directory is (or becomes) a cache of the bucket lineage, the
/// returned hydrator has already landed the shared files, and boot
/// should register its `contexts` and hydrate the rest lazily. An error
/// refuses the boot: either the takeover guard (see the module doc)
/// or a bucket that cannot be verified while local disk has no
/// independent truth to serve.
pub(crate) async fn prepare(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    data_dir: &FsPath,
    take_over: bool,
) -> io::Result<Option<Arc<Hydrator>>> {
    prepare_judged_by(store, root, url, data_dir, take_over, None).await
}

pub(crate) struct Prepared {
    pub(crate) hydrator: Option<Arc<Hydrator>>,
    pub(crate) claimed: Option<ship::WonClaim>,
    /// The generation this boot claimed, if the directory holds nothing
    /// the bucket lacks: no write is lost with it if the boot fails.
    pub(crate) retire_on_failure: Option<ship::WonClaim>,
    pub(crate) dir_lock: std::fs::File,
}

const BOOT_CLAIM_PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 30 });

/// [`prepare`] for a server that is about to serve and ship. A start that
/// takes its state from the bucket, or starts from nothing, also claims
/// the next generation here, before it accepts a write, and hydrates
/// again when another writer shipped between the hydration and the claim.
/// If it cannot claim, it serves when it hydrated, and refuses when it
/// holds nothing. Every other start (a restart of the bucket's current
/// writer, or without `take_over` a directory with writes of its own)
/// leaves the claim to the shipper: `claimed` is `None`. The directory
/// stays locked until the caller drops `dir_lock` or hands it to the
/// registry.
pub(crate) async fn prepare_and_claim(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    data_dir: &FsPath,
    take_over: bool,
) -> io::Result<Prepared> {
    let dir_lock = lock_for_a_start(data_dir)?;
    remove_leftover_staging_files(data_dir)?;
    let former = ship::read_replication_record(data_dir)?;
    let hydrator = prepare(store, root, url, data_dir, take_over).await?;
    let mut prepared = Prepared {
        hydrator,
        claimed: None,
        retire_on_failure: None,
        dir_lock,
    };
    let record = recorded_or_none(data_dir)?;
    let is_cache = record.url == url && record.marks_bucket_cache();
    let never_served = record.bids_before_serving(url);
    let starts_from_nothing = starts_from_nothing(data_dir, url, &record)?;
    let holds_writes_of_its_own =
        !starts_from_nothing && !never_served && record.may_hold_unshipped_writes(url);
    let leaves_the_claim_to_the_shipper = (!is_cache && !starts_from_nothing)
        || (holds_writes_of_its_own && !take_over)
        || (!never_served
            && is_current_writer(store, root, url, &record)
                .await
                .unwrap_or(!starts_from_nothing));
    if leaves_the_claim_to_the_shipper {
        let names_another_bucket = !record.url.is_empty() && record.url != url;
        if never_served {
            record_serving_unclaimed(data_dir, url)?;
        } else if names_another_bucket {
            ship::record_unshipped_write(data_dir)?;
        }
        return Ok(prepared);
    }
    let hydrated = prepared.hydrator.as_ref();
    let hydrated = hydrated.map(|hydrator| hydrator.context_stems());
    crate::registry::refuse_unusable_hydration(data_dir, &hydrated.unwrap_or_default())?;

    let claim = claim_before_serving(store, root, url, data_dir, !holds_writes_of_its_own);
    let claim = within_patience(claim).await;
    let (generation, bid) = match claim {
        Ok(won) => won,
        Err(error) if is_cache && record.holds_a_hydration() => {
            tracing::warn!(%error, "could not claim the replication fence at boot; retrying later");
            record_serving_unclaimed(data_dir, url)?;
            return Ok(prepared);
        }
        Err(error) => {
            return Err(io::Error::other(format!(
                "cannot claim the replication bucket, and this data directory has no \
                 state of its own to serve without it: {error}"
            )));
        }
    };
    let won = ship::WonClaim {
        generation,
        id: bid.id.clone(),
    };
    prepared.retire_on_failure = (!holds_writes_of_its_own).then(|| won.clone());
    let settled = hydrate_all_below(
        store,
        root,
        url,
        data_dir,
        take_over,
        former.as_ref(),
        (generation, bid),
        &mut prepared.hydrator,
    );
    match settled.await {
        Ok(true) => prepared.claimed = Some(won),
        Ok(false) => {}
        Err(error) => {
            if let Some(claim) = &prepared.retire_on_failure {
                ship::retire_generation(store, root, claim).await;
            }
            return Err(error);
        }
    }
    Ok(prepared)
}

async fn within_patience<T, E: Into<io::Error>>(
    lookup: impl Future<Output = Result<T, E>>,
) -> io::Result<T> {
    match tokio::time::timeout(BOOT_CLAIM_PATIENCE, lookup).await {
        Ok(outcome) => outcome.map_err(Into::into),
        Err(elapsed) => Err(elapsed.into()),
    }
}

async fn is_current_writer(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    record: &ship::ReplicationRecord,
) -> io::Result<bool> {
    if record.url != url || !record.may_hold_unshipped_writes(url) {
        return Ok(false);
    }
    let made_the_newest_claim = async || -> io::Result<bool> {
        let Some(newest) = ship::newest_fence(store, root).await? else {
            return Ok(false);
        };
        let landed = ship::landed_claim(store, root, url, record, newest.generation).await?;
        let newest = Some(newest.generation);
        Ok(landed.max(record.claimed_generation) == newest
            && (landed == newest || !ship::recorded_claim_is_lost(store, root, record).await?))
    };
    within_patience(made_the_newest_claim()).await
}

#[allow(clippy::too_many_arguments)]
async fn hydrate_all_below(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    data_dir: &FsPath,
    take_over: bool,
    former: Option<&ship::ReplicationRecord>,
    (generation, bid): (u64, ship::PendingClaim),
    hydrator: &mut Option<Arc<Hydrator>>,
) -> io::Result<bool> {
    loop {
        let record = recorded_or_none(data_dir)?;
        let lookup = async || -> io::Result<Result<ship::ReplicationRecord, u64>> {
            let unseen = ship::newest_unseen_generation(store, root, url, &record, generation);
            if let Some(unseen) = unseen.await? {
                return Ok(Err(unseen));
            }
            let bid = bid.clone();
            let claimed = ship::with_won_bid(store, root, url, &record, generation, bid);
            claimed.await.map(Ok)
        };
        let unseen = match within_patience(lookup()).await {
            Ok(Ok(claimed)) => {
                ship::write_replication_record(data_dir, &claimed)?;
                return Ok(true);
            }
            Ok(Err(unseen)) => unseen,
            Err(error) if record.url == url && record.holds_a_hydration() => {
                tracing::warn!(%error, generation, "could not verify the claim at boot; retrying later");
                record_serving_unclaimed(data_dir, url)?;
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        tracing::info!(
            generation,
            unseen,
            "another writer shipped before this one claimed the bucket; hydrating again"
        );
        *hydrator =
            hydrate_past_the_claim(store, root, url, data_dir, take_over, former, generation)
                .await?;
    }
}

fn starts_from_nothing(
    data_dir: &FsPath,
    url: &str,
    record: &ship::ReplicationRecord,
) -> io::Result<bool> {
    let cut_off_before_serving = record.bids_before_serving(url) && !holds_data_files(data_dir)?;
    Ok(cut_off_before_serving || essentially_empty(data_dir)?)
}

fn record_serving_unclaimed(data_dir: &FsPath, url: &str) -> io::Result<()> {
    let record = recorded_or_none(data_dir)?;
    ship::write_replication_record(data_dir, &record.serving_unclaimed(url))
}

async fn hydrate_past_the_claim(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    data_dir: &FsPath,
    take_over: bool,
    former: Option<&ship::ReplicationRecord>,
    generation: u64,
) -> io::Result<Option<Arc<Hydrator>>> {
    let former = match former {
        Some(record) => {
            let landed = ship::landed_claim(store, root, url, record, generation - 1).await?;
            Some(landed.map_or_else(|| record.clone(), |claimed| record.with_claim(url, claimed)))
        }
        None => None,
    };
    prepare_judged_by(store, root, url, data_dir, take_over, former.as_ref()).await
}

fn recorded_or_none(data_dir: &FsPath) -> io::Result<ship::ReplicationRecord> {
    let on_disk = ship::read_replication_record(data_dir)?;
    Ok(on_disk.unwrap_or_else(ship::ReplicationRecord::of_no_bucket))
}

async fn claim_before_serving(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    data_dir: &FsPath,
    before_serving: bool,
) -> io::Result<(u64, ship::PendingClaim)> {
    let mut record = recorded_or_none(data_dir)?;
    let newest_generation = async || -> io::Result<u64> {
        let newest = ship::newest_fence(store, root).await?;
        Ok(newest.map_or(0, |fence| fence.generation))
    };
    let newest = newest_generation().await?;
    if let ship::OwnClaim::Holds(claimed) =
        ship::own_claim(store, root, url, &record, newest).await?
    {
        record = claimed;
    }
    let admit_all = |_| Ok(());
    let claim = ship::claim_next_generation(
        store,
        root,
        url,
        data_dir,
        Some(&record),
        newest,
        before_serving,
        admit_all,
    );
    let error = match claim.await {
        Ok(won) => return Ok(won),
        Err(error) => error,
    };
    let record = recorded_or_none(data_dir)?;
    let newest_now = newest_generation().await?;
    let landed = ship::landed_claim(store, root, url, &record, newest_now).await?;
    let landed = landed.filter(|generation| *generation > newest);
    match landed.zip(record.pending_claim) {
        Some(answer_was_lost) => Ok(answer_was_lost),
        None => Err(error.into()),
    }
}

async fn prepare_judged_by(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    data_dir: &FsPath,
    take_over: bool,
    former: Option<&ship::ReplicationRecord>,
) -> io::Result<Option<Arc<Hydrator>>> {
    let on_disk = ship::read_replication_record(data_dir)?;
    let record = on_disk.clone().filter(|record| speaks_about(record, url));
    let marks_bucket_cache = |record: &Option<ship::ReplicationRecord>| {
        record
            .as_ref()
            .is_some_and(ship::ReplicationRecord::marks_bucket_cache)
    };
    let cache_mode = marks_bucket_cache(&record);
    let empty = match &on_disk {
        Some(record) => starts_from_nothing(data_dir, url, record)?,
        None => essentially_empty(data_dir)?,
    };

    let fence = match ship::newest_fence(store, root).await {
        Ok(fence) => fence,
        Err(error) => {
            // Unreachable bucket. A directory with its own truth boots
            // degraded (the shipper retries in the background, as
            // ever); a directory with none — empty, or a cache of a
            // lineage it cannot re-verify — must not invent one.
            if !empty && !cache_mode {
                tracing::warn!(
                    error = %error,
                    "replication bucket unreachable at boot; continuing on local truth"
                );
                return boot_from_local_disk(data_dir);
            }
            return Err(io::Error::other(format!(
                "cannot reach the replication bucket, and this data directory has no \
                 independent truth to serve ({}): {error}",
                if empty {
                    "it is empty"
                } else {
                    "it is a cache of the bucket lineage"
                }
            )));
        }
    };

    let Some(fence) = fence else {
        // A virgin bucket: nothing to hydrate from, nothing to depose.
        return boot_from_local_disk(data_dir);
    };
    let own_claim = match &on_disk {
        Some(on_disk) => own_claim_at_boot(store, root, url, on_disk, fence).await?,
        None => ship::OwnClaim::NotMade,
    };
    let never_served = (record.is_some() || empty)
        && on_disk
            .as_ref()
            .is_some_and(|on_disk| on_disk.bids_before_serving(url));
    let may_drop_local_writes = take_over || !holds_acknowledged_writes(data_dir)?;
    let (record, made_newest_claim) = match own_claim {
        ship::OwnClaim::NotMade => (record, false),
        ship::OwnClaim::Holds(claimed) => {
            let newest = claimed.claimed_generation == Some(fence.generation);
            (Some(claimed), newest)
        }
        ship::OwnClaim::LeftUnverified { claimed, .. } if never_served => {
            (record, claimed == fence.generation)
        }
        ship::OwnClaim::LeftUnverified { claimed, unseen } => {
            let newest = claimed == fence.generation;
            if newest && !may_drop_local_writes {
                return Err(served_beside_another_writer(unseen));
            }
            let was_hydrated = record
                .as_ref()
                .is_some_and(|record| record.hydrated_from.is_some());
            if newest && was_hydrated {
                (record, newest)
            } else {
                let as_claimed = on_disk.as_ref().map(|it| it.with_claim(url, claimed));
                if let Some(as_claimed) = &as_claimed
                    && take_over
                    && !was_hydrated
                {
                    ship::write_replication_record(data_dir, as_claimed)?;
                }
                (as_claimed, newest)
            }
        }
    };
    let pending_claim = on_disk
        .as_ref()
        .filter(|_| made_newest_claim)
        .and_then(|on_disk| on_disk.pending_claim.clone())
        .map(|pending| ship::PendingClaim {
            before_serving: true,
            ..pending
        });
    let cache_mode = marks_bucket_cache(&record);
    let claim_is_lost = match bucket_lost_claim(store, root, record.as_ref(), Some(fence)).await {
        Err(error) if !empty && !cache_mode => {
            tracing::warn!(
                %error,
                "cannot look up this directory's claim at boot; continuing on local truth"
            );
            false
        }
        looked_up => looked_up?,
    };
    if !claim_is_lost
        && record.as_ref().and_then(|record| record.claimed_generation) == Some(fence.generation)
    {
        // The bucket's newest writer was this very directory: local
        // disk is the lineage's tip (plus any un-shipped tail, which
        // WAL replay recovers) — the warm restart.
        return resume_hydration(store, root, data_dir, record.as_ref()).await;
    }

    let claim_with_local_writes = record
        .as_ref()
        .filter(|record| record.hydrated_from.is_some() && !may_drop_local_writes)
        .and_then(|record| record.claimed_generation)
        .filter(|_| claim_is_lost);
    let refuse_to_drop_local_writes = |warning: &str| match claim_with_local_writes {
        Some(claimed) => Err(bucket_no_longer_holds_claim(
            claimed,
            &format!(
                "{warning}starting this server could replace data that exists nowhere else with \
                 the bucket's. Its data was left as it is: save it with `taguru export`, then \
                 pass --take-over or set TAGURU_TAKEOVER=1"
            ),
        )),
        None => Ok(()),
    };

    let could_drop_unclaimed_writes = cache_mode
        && !may_drop_local_writes
        && on_disk
            .as_ref()
            .is_some_and(|on_disk| on_disk.has_served_unclaimed(url));

    if !take_over
        && !made_newest_claim
        && let Some(live) = liveness(store, root, fence).await?
        && live < ship::TAKEOVER_GRACE
    {
        let would_depose = format!(
            "the bucket's newest generation ({}) showed life {}s ago and is not retired — \
             a live writer may still own it, and starting this server would depose it",
            fence.generation,
            live.as_secs(),
        );
        refuse_to_drop_local_writes(&format!("{would_depose}; "))?;
        if could_drop_unclaimed_writes {
            let local_writes = served_beside_another_writer(fence.generation);
            return Err(io::Error::other(format!("{would_depose}; {local_writes}")));
        }
        return Err(io::Error::other(format!(
            "{would_depose} (starting a writer against a bucket IS the takeover). If that is \
             intended, pass --take-over or set TAGURU_TAKEOVER=1: this server then serves \
             without whatever that writer had not shipped. A writer that marked its \
             generation retired when it stopped never trips this. One that crashed, or that \
             was stopped without that mark because its last shipping cycle failed or kept a \
             change back, or because its generation had no manifest yet (its log says so at \
             the stop; restarting it on its own data directory ships what the bucket \
             lacks), ages out of it in {}s",
            ship::TAKEOVER_GRACE.as_secs(),
        )));
    }

    if !empty && !cache_mode {
        // Real data, no cache marker: the pre-#128 posture, preserved —
        // local disk is the truth and the claim will contest the
        // bucket, not submit to it.
        return contest_from_local_disk(
            data_dir,
            record.as_ref(),
            fence.generation,
            claim_is_lost,
            take_over,
        );
    }

    let generation = match ship::newest_complete_generation(store.as_ref(), root).await {
        Ok(generation) => generation,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Claims exist but no baseline ever finished: there is no
            // lineage to inherit. An empty directory starting fresh is
            // the honest outcome.
            tracing::warn!(
                error = %error,
                "the bucket has no complete generation; starting fresh from local disk"
            );
            return contest_from_local_disk(
                data_dir,
                record.as_ref(),
                fence.generation,
                claim_is_lost && !empty,
                take_over,
            );
        }
        Err(error) => return Err(error),
    };
    let generation_root = ship::gen_root(root, generation);
    let Some(manifest) = ship::read_manifest(store.as_ref(), &generation_root).await? else {
        return Err(io::Error::other(format!(
            "generation {generation} predates the shipping manifest, so a lazy boot \
             cannot verify local files against it — materialize it explicitly with \
             `taguru restore --out DIR` and boot from that, or let a current writer \
             ship once to refresh the bucket"
        )));
    };

    let landed_here = record
        .as_ref()
        .is_some_and(|record| record.names_landed_hydration(generation, &manifest));
    if landed_here && holds_data_files(data_dir)? {
        let owed = hydrating_stems(data_dir)?;
        let last = LastShipment::by(store, root, record.as_ref());
        return resume_from(&last, data_dir, generation, manifest, owed).await;
    }

    refuse_to_drop_local_writes("")?;
    if could_drop_unclaimed_writes {
        return Err(served_beside_another_writer(fence.generation));
    }

    // From here the directory IS a cache of the lineage: create it if
    // this is its very first boot, then record cache mode durably
    // before hydrating anything, so a crash mid-hydration resumes
    // as cache mode (re-verify everything) instead of booting a
    // half-materialized directory as truth. The directory's own entry
    // in ITS parent needs the same durability: every file this
    // hydration writes later fsyncs its own directory, but a fresh
    // `data_dir` never existed until this call, and power loss right
    // after can still drop its directory entry wholesale.
    std::fs::create_dir_all(data_dir)?;
    crate::storage::fsync_parent_dir(data_dir)?;
    manifest.warn_of_held_back_contexts();
    let hydrated_manifest = Some(manifest.digest());
    let hydrator = Arc::new(Hydrator::new(
        Arc::clone(store),
        generation,
        generation_root,
        data_dir.to_path_buf(),
        manifest,
        LanePolicy::KeepAckedTail,
    ));
    ship::forget_landed_hydration(data_dir)?;
    let last_shipped_as = former
        .filter(|former| former.url == url)
        .or(record.as_ref());
    let last = LastShipment::by(store, root, last_shipped_as);
    hydrator.settle_local_tails(&last).await?;
    let former_shipment = match hydrator.holds_a_local_log()? {
        true => last.get().await?,
        false => None,
    };
    let (judged_from, judged_manifest) = match former_shipment {
        Some(shipment) => (Some(shipment.generation), Some(shipment.manifest.digest())),
        None => (
            record.as_ref().and_then(|record| record.hydrated_from),
            record.as_ref().and_then(|record| record.hydrated_manifest),
        ),
    };
    // Written in TWO phases, exactly like `prepare_replica` below: a
    // degraded `serve --replica` boot trusts `hydrated_from.is_some()`
    // as proof this directory finished a verified hydration against
    // that generation once. Claiming it before `hydrate_shared` even
    // runs would let a crash or error mid-hydration leave a record
    // that overclaims a cache no replica may actually trust — phase
    // one only marks the directory as this URL's cache workspace
    // (carrying forward whatever an EARLIER hydration verified, or
    // the shipment the local logs were just judged by, so that a retry
    // judges them the same way without the claim), and phase two
    // advances `hydrated_from` to this generation only after the
    // shared hydration actually lands.
    ship::write_replication_record(
        data_dir,
        &ship::ReplicationRecord {
            url: url.to_string(),
            claimed_generation: None,
            claim_id: None,
            claims_since: None,
            hydrated_from: judged_from,
            hydrated_manifest: judged_manifest,
            hydration_landed: false,
            pending_claim: pending_claim.clone(),
        },
    )?;

    let report = hydrator.hydrate_shared().await?;
    mark_hydrating_durably(data_dir, &hydrator.context_stems())?;
    ship::write_replication_record(
        data_dir,
        &ship::ReplicationRecord {
            url: url.to_string(),
            claimed_generation: None,
            claim_id: None,
            claims_since: None,
            hydrated_from: Some(generation),
            hydrated_manifest,
            hydration_landed: true,
            pending_claim,
        },
    )?;
    tracing::info!(
        generation,
        contexts = hydrator.context_stems().len(),
        shared_fetched = report.fetched,
        shared_reused = report.reused,
        removed = report.removed,
        "hydrating from the bucket — shared files landed; context families \
         hydrate on preload, first touch, or the background fill",
    );
    Ok(Some(hydrator))
}

fn speaks_about(record: &ship::ReplicationRecord, url: &str) -> bool {
    if record.url != url && !record.url.is_empty() {
        tracing::warn!(
            recorded = %record.url,
            configured = %url,
            "the data directory's replication record names a different bucket; \
             treating this directory as new to the configured one"
        );
    }
    record.url == url
}

fn holds_acknowledged_writes(data_dir: &FsPath) -> io::Result<bool> {
    match data_dir.try_exists()? {
        true => holds_data_files(data_dir),
        false => Ok(false),
    }
}

fn served_beside_another_writer(generation: u64) -> io::Error {
    io::Error::other(format!(
        "this directory may hold changes the bucket never received, and starting this server \
         could replace them with another writer's data from the bucket (generation {generation}). \
         Its data was left as it is: save what the bucket lacks with `taguru export`, then pass \
         --take-over or set TAGURU_TAKEOVER=1"
    ))
}

async fn bucket_lost_claim(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    record: Option<&ship::ReplicationRecord>,
    newest: Option<ship::FenceInfo>,
) -> io::Result<bool> {
    let Some(record) = record else {
        return Ok(false);
    };
    let Some(claimed) = record.claimed_generation else {
        return Ok(false);
    };
    match newest {
        Some(newest) if newest.generation >= claimed => {
            let looked_up = ship::recorded_claim_is_lost(store, root, record).await;
            looked_up.map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "cannot tell whether the bucket still holds this directory's claim \
                         (generation {claimed}): {error}"
                    ),
                )
            })
        }
        _ => Ok(true),
    }
}

fn bucket_no_longer_holds_claim(claimed: u64, consequence: &str) -> io::Error {
    io::Error::other(format!(
        "this directory claimed the bucket as a writer (generation {claimed}), and the \
         bucket no longer holds that claim (it was emptied, recreated or rolled back, or \
         the claim's object under fence/ was deleted): {consequence}"
    ))
}

async fn own_claim_at_boot(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    on_disk: &ship::ReplicationRecord,
    newest: ship::FenceInfo,
) -> io::Result<ship::OwnClaim> {
    ship::own_claim(store, root, url, on_disk, newest.generation)
        .await
        .map_err(|error| cannot_identify_newest_claim(newest, error))
}

fn cannot_identify_newest_claim(newest: ship::FenceInfo, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "cannot tell whether this directory made the bucket's newest claim \
             (generation {}): {error}",
            newest.generation
        ),
    )
}

async fn own_landed_claim(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    on_disk: Option<&ship::ReplicationRecord>,
    newest: ship::FenceInfo,
) -> io::Result<Option<ship::ReplicationRecord>> {
    let Some(record) = on_disk else {
        return Ok(None);
    };
    let landed = ship::landed_claim(store, root, url, record, newest.generation)
        .await
        .map_err(|error| cannot_identify_newest_claim(newest, error))?;
    Ok(landed.map(|generation| record.with_claim(url, generation)))
}

fn if_readable<T>(outcome: io::Result<T>) -> io::Result<Option<T>> {
    match outcome {
        Ok(value) => Ok(Some(value)),
        Err(error) if is_unreadable(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_unreadable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::NotFound
    )
}

struct Shipment {
    generation: u64,
    root: StorePath,
    manifest: Manifest,
}

struct LastShipment<'a> {
    store: &'a Arc<dyn ObjectStore>,
    root: &'a StorePath,
    record: Option<&'a ship::ReplicationRecord>,
    found: tokio::sync::OnceCell<Option<Shipment>>,
}

impl<'a> LastShipment<'a> {
    fn by(
        store: &'a Arc<dyn ObjectStore>,
        root: &'a StorePath,
        record: Option<&'a ship::ReplicationRecord>,
    ) -> Self {
        Self {
            store,
            root,
            record,
            found: tokio::sync::OnceCell::new(),
        }
    }

    async fn get(&self) -> io::Result<Option<&Shipment>> {
        let found = self.found.get_or_try_init(|| self.find()).await?;
        Ok(found.as_ref())
    }

    async fn vouches_for_unlisted(&self, log: &str, lineage: &Manifest) -> io::Result<bool> {
        let Some(shipment) = self.get().await? else {
            return Ok(false);
        };
        let then = &shipment.manifest;
        let held_without_log =
            !then.lanes.contains_key(log) && shipped_log_len(then, log) == Some(0);
        let was_recreated =
            lost_a_log_or_snapshot(ship::lane_stem(log), |name| lists(then, name), lineage);
        Ok(held_without_log && !was_recreated)
    }

    async fn find(&self) -> io::Result<Option<Shipment>> {
        let Some(record) = self.record else {
            return Ok(None);
        };
        if let Some(claimed) = record.claimed_generation
            && !ship::recorded_claim_is_lost(self.store, self.root, record).await?
            && let Some(shipment) = self.shipped_since(record.claims_since, claimed).await?
        {
            return Ok(Some(shipment));
        }
        let Some(hydrated_from) = record.hydrated_from else {
            return Ok(None);
        };
        let shipment = self.shipment(hydrated_from).await?;
        Ok(
            shipment
                .filter(|shipment| record.hydrated_manifest == Some(shipment.manifest.digest())),
        )
    }

    async fn shipped_since(
        &self,
        first_claimed: Option<u64>,
        claimed: u64,
    ) -> io::Result<Option<Shipment>> {
        if let Some(shipment) = self.shipment(claimed).await? {
            return Ok(Some(shipment));
        }
        let earlier =
            ship::newest_complete_generation_below(self.store.as_ref(), self.root, claimed);
        match (if_readable(earlier.await)?, first_claimed) {
            (Some(earlier), Some(first)) if earlier >= first => self.shipment(earlier).await,
            _ => Ok(None),
        }
    }

    async fn shipment(&self, generation: u64) -> io::Result<Option<Shipment>> {
        let root = ship::gen_root(self.root, generation);
        let manifest = if_readable(ship::read_manifest(self.store.as_ref(), &root).await)?;
        Ok(manifest.flatten().map(|manifest| Shipment {
            generation,
            root,
            manifest,
        }))
    }
}

fn contest_from_local_disk(
    data_dir: &FsPath,
    record: Option<&ship::ReplicationRecord>,
    newest_generation: u64,
    claim_is_lost: bool,
    take_over: bool,
) -> io::Result<Option<Arc<Hydrator>>> {
    let is_superseded =
        record.is_some_and(|record| record.is_superseded_writer(newest_generation, claim_is_lost));
    if !take_over && is_superseded {
        return Err(io::Error::other(format!(
            "another writer claimed the bucket (generation {newest_generation}) after this \
             directory last did, and starting this server would replace that writer's data \
             with the older data here. If that is intended, pass --take-over or set \
             TAGURU_TAKEOVER=1; to continue from the bucket instead, start on an empty \
             directory"
        )));
    }
    boot_from_local_disk(data_dir)
}

fn boot_from_local_disk(data_dir: &FsPath) -> io::Result<Option<Arc<Hydrator>>> {
    match hydrating_stems(data_dir)?.len() {
        0 => Ok(None),
        owed => Err(unfinished_hydration(
            owed,
            "the configured bucket cannot supply them; configure the one this \
             directory was hydrating from",
        )),
    }
}

fn unfinished_hydration(owed: usize, reason: &str) -> io::Error {
    io::Error::other(format!(
        "this data directory still waits for {owed} context(s) from the bucket, and \
         starting without them would drop them from the lineage: {reason}"
    ))
}

async fn resume_hydration(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    data_dir: &FsPath,
    record: Option<&ship::ReplicationRecord>,
) -> io::Result<Option<Arc<Hydrator>>> {
    let owed = hydrating_stems(data_dir)?;
    if owed.is_empty() {
        return Ok(None);
    }
    let unfinished = |reason: String| unfinished_hydration(owed.len(), &reason);
    let hydrated_from = record.and_then(|record| record.hydrated_from);
    let generation = hydrated_from.ok_or_else(|| {
        unfinished(format!(
            "{} does not name the generation that holds them",
            ship::REPLICATION_RECORD
        ))
    })?;
    let manifest = ship::read_manifest(store.as_ref(), &ship::gen_root(root, generation))
        .await
        .map_err(|error| unfinished(format!("reading generation {generation}: {error}")))?
        .ok_or_else(|| unfinished(format!("generation {generation} has no shipping manifest")))?;
    let last = LastShipment::by(store, root, record);
    resume_from(&last, data_dir, generation, manifest, owed).await
}

async fn resume_from(
    last: &LastShipment<'_>,
    data_dir: &FsPath,
    generation: u64,
    manifest: Manifest,
    owed: BTreeSet<String>,
) -> io::Result<Option<Arc<Hydrator>>> {
    if owed.is_empty() {
        return Ok(None);
    }
    let hydrator = Hydrator::new(
        Arc::clone(last.store),
        generation,
        ship::gen_root(last.root, generation),
        data_dir.to_path_buf(),
        manifest,
        LanePolicy::KeepAckedTail,
    );
    hydrator
        .inner
        .lock()
        .states
        .retain(|stem, _| owed.contains(stem));
    let pending = hydrator.context_stems();
    for stem in owed.iter().filter(|stem| !pending.contains(stem)) {
        tracing::warn!(
            stem,
            generation,
            "the generation being hydrated no longer carries this context; not waiting for it"
        );
        clear_hydrating_durably(data_dir, stem)?;
    }
    hydrator.settle_local_tails(last).await?;
    for stem in &pending {
        hydrator.catch_up_owed_family(stem).await?;
    }
    tracing::info!(
        generation,
        contexts = pending.len(),
        "resuming an unfinished hydration from the bucket",
    );
    Ok(Some(Arc::new(hydrator)))
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct LandedSidecar {
    #[serde(flatten)]
    extent: ManifestFile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    replacements: Vec<String>,
}

impl LandedSidecar {
    fn of(bytes: Vec<u8>) -> Self {
        Self {
            extent: ManifestFile::of(&bytes),
            content: String::from_utf8(bytes).ok(),
            replacements: Vec::new(),
        }
    }
}

struct ShippedSidecar {
    bytes: Option<Vec<u8>>,
    moved_to: Option<Manifest>,
}

fn mark_hydrating_durably(data_dir: &FsPath, stems: &[String]) -> io::Result<()> {
    for stem in stems {
        let landed = std::fs::read(meta_path(data_dir, stem)).ok();
        record_landed_sidecar(data_dir, stem, landed.map(LandedSidecar::of).as_ref())?;
    }
    Ok(())
}

fn record_landed_sidecar(
    data_dir: &FsPath,
    stem: &str,
    landed: Option<&LandedSidecar>,
) -> io::Result<()> {
    let marker = serde_json::to_vec(&landed)?;
    crate::storage::write_atomic(&hydrating_marker_path(data_dir, stem), &marker)
}

fn sidecar_extent(data_dir: &FsPath, stem: &str) -> Option<ManifestFile> {
    local_extent(&meta_path(data_dir, stem)).ok().flatten()
}

fn local_extent(path: &FsPath) -> io::Result<Option<ManifestFile>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(ManifestFile::of(&bytes))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn snapshot_watermark(name: &str, bytes: &[u8]) -> Option<u64> {
    if name.ends_with(".passages.bin") {
        crate::passages::snapshot_watermark(bytes)
    } else {
        taguru::context::Context::from_bytes(bytes)
            .ok()
            .map(|context| context.applied_seq())
    }
}

fn log_continues_from(log: &[u8], watermark: u64) -> bool {
    let newline_restored = [log, b"\n"].concat();
    let as_replay_reads_it = match log.ends_with(b"\n") {
        true => log,
        false => &newline_restored,
    };
    crate::wal::shippable_records(as_replay_reads_it)
        .or_else(|_| crate::wal::shippable_records(log))
        .is_ok_and(|records| {
            records
                .first()
                .is_none_or(|first| first.seq <= watermark + 1)
        })
}

fn has_diverged(local: &[u8], shipped: &[u8]) -> bool {
    !shipped.starts_with(local)
}

fn remove_if_present(path: &FsPath) -> io::Result<bool> {
    match crate::storage::remove_persisted_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn lists(manifest: &Manifest, name: &str) -> bool {
    manifest.files.contains_key(name) || manifest.lanes.contains_key(name)
}

fn lost_a_log_or_snapshot(stem: &str, was_listed: impl Fn(&str) -> bool, now: &Manifest) -> bool {
    crate::registry::context_files(stem)
        .iter()
        .filter(|name| ship::parent_snapshot_of(name).is_some() || log_over(name).is_some())
        .any(|name| was_listed(name) && !lists(now, name))
}

fn shipped_log_len(manifest: &Manifest, name: &str) -> Option<u64> {
    let image = ship::parent_snapshot_of(name).map(|_| format!("{}.ctx", ship::lane_stem(name)))?;
    match manifest.lanes.get(name) {
        Some(lane) => Some(lane.len),
        None => manifest.files.contains_key(&image).then_some(0),
    }
}

fn log_over(snapshot: &str) -> Option<String> {
    let graph = snapshot
        .strip_suffix(".ctx")
        .map(|stem| format!("{stem}.wal.jsonl"));
    let passages = snapshot
        .strip_suffix(".passages.bin")
        .map(|stem| format!("{stem}.passages.wal.jsonl"));
    graph.or(passages)
}

fn is_same_snapshot(ours: Option<ManifestFile>, theirs: Option<ManifestFile>) -> bool {
    match (ours, theirs) {
        (Some(ours), Some(theirs)) => ours.is_same_content(&theirs),
        (None, None) => true,
        _ => false,
    }
}

const SET_ASIDE_LOGS: &str = "set-aside-logs";

fn first_free_name(dir: &FsPath, earliest: u128, name: &str) -> io::Result<PathBuf> {
    (earliest..)
        .map(|stamp| dir.join(format!("{stamp}-{name}")))
        .find_map(|kept| match kept.try_exists() {
            Ok(true) => None,
            Ok(false) => Some(Ok(kept)),
            Err(error) => Some(Err(error)),
        })
        .expect("a directory cannot hold a file for every stamp")
}

fn set_log_aside(data_dir: &FsPath, name: &str) -> io::Result<()> {
    let dir = data_dir.join(SET_ASIDE_LOGS);
    std::fs::create_dir_all(&dir)?;
    crate::storage::fsync_dir(data_dir)?;
    let since_epoch = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let kept = first_free_name(&dir, since_epoch.as_millis(), name)?;
    crate::storage::rename_persisted_file(data_dir.join(name), &kept)?;
    crate::storage::fsync_dir(&dir)?;
    crate::storage::fsync_dir(data_dir)?;
    tracing::warn!(
        log = %name,
        kept = %kept.display(),
        "the local log does not provably continue what the bucket holds; it is not \
         replayed, and its un-shipped writes stay in the kept file until you delete it",
    );
    Ok(())
}

fn recorded_sidecar(data_dir: &FsPath, stem: &str) -> Option<Option<LandedSidecar>> {
    let marker = std::fs::read(hydrating_marker_path(data_dir, stem)).ok()?;
    serde_json::from_slice(&marker).ok()
}

fn sidecar_is_as_landed(data_dir: &FsPath, stem: &str) -> bool {
    match (
        recorded_sidecar(data_dir, stem),
        sidecar_extent(data_dir, stem),
    ) {
        (Some(Some(landed)), Some(local)) => landed.extent.is_consistent_with(&local),
        (Some(None), None) => true,
        _ => false,
    }
}

fn hydrating_stems(data_dir: &FsPath) -> io::Result<BTreeSet<String>> {
    let mut stems = BTreeSet::new();
    let entries = match std::fs::read_dir(data_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(stems),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) == Some(HYDRATING_MARKER_EXTENSION)
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            stems.insert(stem.to_string());
        }
    }
    Ok(stems)
}

pub(crate) fn abandon_family(
    hydrator: Option<&Hydrator>,
    data_dir: &FsPath,
    stem: &str,
) -> io::Result<()> {
    match hydrator {
        Some(hydrator) => hydrator.veto(stem),
        None => clear_hydrating_durably(data_dir, stem),
    }
}

fn clear_hydrating_durably(data_dir: &FsPath, stem: &str) -> io::Result<()> {
    let marker = hydrating_marker_path(data_dir, stem);
    if marker.try_exists()? {
        crate::storage::remove_persisted_file(&marker)?;
    }
    crate::storage::fsync_parent_dir(&marker)
}

pub(crate) async fn lock_and_prepare_replica(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    data_dir: &FsPath,
) -> io::Result<(Arc<Hydrator>, std::fs::File)> {
    let dir_lock = lock_for_a_start(data_dir)?;
    let hydrator = prepare_replica(store, root, url, data_dir).await?;
    Ok((hydrator, dir_lock))
}

/// The replica's boot decision — [`prepare`]'s sibling with the writer
/// posture stripped out: a replica never claims a generation, never
/// heartbeats, never deposes anyone (so the takeover guard does not
/// apply), and its directory is never "local truth" — it is a cache of
/// the bucket lineage, always re-verified, with any writer-role log
/// tail truncated ([`LanePolicy::ShippedExact`]). What remains of the
/// table:
///
/// - A directory with real data and NO replication record is refused:
///   it is somebody's truth (a pre-replication writer, a restore), and
///   a replica would verify-and-replace its files against the bucket.
///   Deliberately strict — the operator points a replica at an empty
///   directory, or at that replica's own previous cache.
/// - A directory whose record claims the bucket's NEWEST generation is
///   refused: that is the current writer's directory, and demoting it
///   would discard its un-shipped tail — data with no other home. A
///   FORMER writer (its claim deposed by a newer one) demotes freely;
///   its divergent tail is already lost to the lineage, and truncating
///   it merely says so. A bucket that is unreachable, or no longer
///   holds the recorded claim (emptied, recreated or rolled back),
///   cannot show that a newer writer took over from this one, so the
///   directory is refused there.
/// - An unreachable bucket degrades a replica's own cache to serving
///   its last watermark (the tailer keeps trying) and refuses an empty
///   directory (nothing to serve). A virgin bucket serves empty until
///   its first complete generation appears — the tailer provisions the
///   target the moment one does.
pub(crate) async fn prepare_replica(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    url: &str,
    data_dir: &FsPath,
) -> io::Result<Arc<Hydrator>> {
    let on_disk = ship::read_replication_record(data_dir)?;
    let record = on_disk.clone().filter(|record| speaks_about(record, url));
    let empty = essentially_empty(data_dir)?;
    if !empty && record.is_none() {
        return Err(io::Error::other(
            "this data directory holds data that is not a cache of the configured \
             bucket — a replica serves the bucket lineage and would verify (and \
             replace) local files against it. Point the replica at an empty \
             directory, or at its own previous cache; a writer's directory keeps \
             its meaning only under `serve` without --replica",
        ));
    }

    let served_unclaimed = !empty
        && record
            .as_ref()
            .is_some_and(|record| record.has_served_unclaimed(url));
    let refuse_unshipped_writes = || match served_unclaimed {
        true => Err(io::Error::other(
            "this directory accepted changes that no claim on the bucket covers: \
             a replica would delete what the bucket lacks. Start it with `serve` (as the \
             writer), or save its data with `taguru export` and point the replica at a \
             different directory",
        )),
        false => Ok(()),
    };

    let recorded_claim = record
        .as_ref()
        .and_then(|record| record.claimed_generation)
        .filter(|_| !empty);

    let unprovisioned = || {
        Arc::new(Hydrator::unprovisioned(
            Arc::clone(store),
            data_dir.to_path_buf(),
            LanePolicy::ShippedExact,
        ))
    };

    let fence = match ship::newest_fence(store, root).await {
        Ok(fence) => fence,
        Err(error) => {
            refuse_unshipped_writes()?;
            if let Some(claimed) = recorded_claim {
                return Err(io::Error::other(format!(
                    "cannot reach the replication bucket, and this directory claimed it as a \
                     writer (generation {claimed}): without the bucket a replica cannot tell \
                     whether another writer has taken over since, and could delete writes that \
                     exist nowhere else. Start it again once the bucket is reachable, or point \
                     the replica at a different directory: {error}"
                )));
            }
            // Degraded boot serves only a VERIFIED cache: a directory
            // whose record carries `hydrated_from` completed a shared
            // hydration against that generation once (the second half
            // of the two-phase record write below). A directory that
            // never got that far — empty, or mid-first-conversion when
            // it crashed — has nothing this replica can honestly
            // serve, and a demoted writer's un-shipped tail must never
            // slip out through that gap.
            if !empty
                && record
                    .as_ref()
                    .is_some_and(|record| record.hydrated_from.is_some())
            {
                // A cache with local files serves its last watermark
                // while the tailer keeps knocking — read availability
                // is the whole point of a replica.
                tracing::warn!(
                    error = %error,
                    "replication bucket unreachable at boot; serving the cache's \
                     last watermark until the tailer reaches it"
                );
                if let Err(error) = ship::forget_landed_hydration(data_dir) {
                    tracing::warn!(%error, "could not update {}", ship::REPLICATION_RECORD);
                }
                return Ok(unprovisioned());
            }
            return Err(io::Error::other(format!(
                "cannot reach the replication bucket, and this replica has nothing \
                 to serve yet ({}): {error}",
                if empty {
                    "its directory is empty"
                } else {
                    "its hydration never completed, so it is not yet a verified cache"
                }
            )));
        }
    };

    if let Some(claimed) = recorded_claim
        && bucket_lost_claim(store, root, record.as_ref(), fence).await?
    {
        return Err(bucket_no_longer_holds_claim(
            claimed,
            "a replica could delete data that exists nowhere else. Point the replica at an \
             empty directory, and save what the bucket lacks with `taguru export` before you \
             start this one again",
        ));
    }

    let record = match fence {
        Some(fence) => own_landed_claim(store, root, url, on_disk.as_ref(), fence).await?,
        None => None,
    }
    .or(record);
    if let Some(fence) = fence
        && record.as_ref().and_then(|record| record.claimed_generation) == Some(fence.generation)
    {
        return Err(io::Error::other(format!(
            "this directory is the bucket's newest writer (generation {}): a replica \
             would demote it to a cache and truncate its un-shipped log tail — data \
             with no other home. Start it with `serve` (as the writer), or point the \
             replica at a different directory",
            fence.generation,
        )));
    }
    refuse_unshipped_writes()?;

    let generation = match ship::newest_complete_generation(store.as_ref(), root).await {
        Ok(generation) => generation,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A virgin bucket, or claimants that all died mid-baseline:
            // nothing to tail yet. Serve what the cache holds (nothing,
            // for an empty directory) and let the tailer provision the
            // target when the first complete generation lands.
            tracing::info!(
                error = %error,
                "no complete generation to replicate yet; serving until one appears"
            );
            std::fs::create_dir_all(data_dir)?;
            crate::storage::fsync_parent_dir(data_dir)?;
            remove_leftover_staging_files(data_dir)?;
            ship::write_replication_record(
                data_dir,
                &ship::ReplicationRecord {
                    url: url.to_string(),
                    claimed_generation: None,
                    claim_id: None,
                    claims_since: None,
                    hydrated_from: record.as_ref().and_then(|record| record.hydrated_from),
                    hydrated_manifest: None,
                    hydration_landed: false,
                    pending_claim: None,
                },
            )?;
            return Ok(unprovisioned());
        }
        Err(error) => return Err(error),
    };
    let generation_root = ship::gen_root(root, generation);
    let Some(manifest) = ship::read_manifest(store.as_ref(), &generation_root).await? else {
        return Err(io::Error::other(format!(
            "generation {generation} predates the shipping manifest, so a replica \
             cannot verify or tail it — let a current writer ship once to refresh \
             the bucket"
        )));
    };

    // From here the directory IS a cache of the lineage — and never a
    // writer's truth again until a writer-mode boot claims over it.
    // The record is written in TWO phases, deliberately inverted from
    // the writer path's write-first order (there, an early record
    // makes a crashed half-hydration re-verify instead of booting as
    // truth; here, degraded boot TRUSTS the record, so it must not
    // overpromise): phase one drops any stale claim (the newest-writer
    // refusal above is why none can be current) and marks the
    // directory as this URL's replica workspace — keeping whatever
    // generation an EARLIER completed hydration verified — and only
    // after the shared hydration lands does phase two advance
    // `hydrated_from` to this generation. A crash in between leaves a
    // record that promises no more than what was actually verified:
    // a first conversion that never finished stays un-servable while
    // the bucket is unreachable, and a demoted writer's un-shipped
    // tail cannot leak through a half-converted directory.
    std::fs::create_dir_all(data_dir)?;
    crate::storage::fsync_parent_dir(data_dir)?;
    remove_leftover_staging_files(data_dir)?;
    ship::write_replication_record(
        data_dir,
        &ship::ReplicationRecord {
            url: url.to_string(),
            claimed_generation: None,
            claim_id: None,
            claims_since: None,
            hydrated_from: record.as_ref().and_then(|record| record.hydrated_from),
            hydrated_manifest: record.as_ref().and_then(|record| record.hydrated_manifest),
            hydration_landed: false,
            pending_claim: None,
        },
    )?;

    let hydrator = Arc::new(Hydrator::new(
        Arc::clone(store),
        generation,
        generation_root,
        data_dir.to_path_buf(),
        manifest,
        LanePolicy::ShippedExact,
    ));
    let report = hydrator.hydrate_shared().await?;
    ship::write_replication_record(
        data_dir,
        &ship::ReplicationRecord {
            url: url.to_string(),
            claimed_generation: None,
            claim_id: None,
            claims_since: None,
            hydrated_from: Some(generation),
            hydrated_manifest: None,
            hydration_landed: false,
            pending_claim: None,
        },
    )?;
    tracing::info!(
        generation,
        contexts = hydrator.context_stems().len(),
        shared_fetched = report.fetched,
        shared_reused = report.reused,
        removed = report.removed,
        "replica hydrating from the bucket — shared files landed; context \
         families hydrate on preload, first touch, or the tailer",
    );
    Ok(hydrator)
}

/// How recently the generation showed life: the youngest of its fence
/// claim and its last heartbeat, as an age — `None` when the writer
/// retired cleanly (which is a statement, not an age).
async fn liveness(
    store: &Arc<dyn ObjectStore>,
    root: &StorePath,
    fence: ship::FenceInfo,
) -> io::Result<Option<Duration>> {
    let generation_root = ship::gen_root(root, fence.generation);
    if let Some(_retired) =
        head_modified(store, &generation_root.clone().join(ship::RETIRED_MARKER)).await?
    {
        return Ok(None);
    }
    let heartbeat =
        head_modified(store, &generation_root.clone().join(ship::HEARTBEAT_MARKER)).await?;
    let newest = [fence.claimed, heartbeat].into_iter().flatten().max();
    // A stamp the local clock claims is in the future reads as age
    // zero: skew must widen the guard, never disarm it.
    Ok(newest.map(|at| {
        SystemTime::now()
            .duration_since(at)
            .unwrap_or(Duration::ZERO)
    }))
}

/// The object's `last_modified` by the store's clock, or `None` when
/// it does not exist.
pub(crate) async fn head_modified(
    store: &Arc<dyn ObjectStore>,
    key: &StorePath,
) -> io::Result<Option<SystemTime>> {
    Ok(head_stamp(store, key).await?.map(|stamp| stamp.modified))
}

/// What identifies one write of an object, for "did it change?" checks.
///
/// `last_modified` alone is not enough: cloud stores report it at
/// one-second granularity, so two PUTs inside the same second (the
/// shipper re-PUTs `complete` every cycle, possibly every 100ms) carry
/// identical timestamps. The ETag (and version, where the store keeps
/// one) differ per write, so comparing the whole stamp catches them.
/// A spurious difference only costs an idempotent re-apply; a missed
/// one leaves a replica stale, so every available field participates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObjectStamp {
    /// `last_modified` by the store's clock.
    pub(crate) modified: SystemTime,
    pub(crate) e_tag: Option<String>,
    pub(crate) version: Option<String>,
}

/// The object's [`ObjectStamp`], or `None` when it does not exist.
pub(crate) async fn head_stamp(
    store: &Arc<dyn ObjectStore>,
    key: &StorePath,
) -> io::Result<Option<ObjectStamp>> {
    use object_store::ObjectStoreExt;
    match store.head(key).await {
        Ok(meta) => Ok(Some(ObjectStamp {
            modified: SystemTime::from(meta.last_modified),
            e_tag: meta.e_tag,
            version: meta.version,
        })),
        Err(object_store::Error::NotFound { .. }) => Ok(None),
        Err(error) => Err(io::Error::other(format!("checking {key}: {error}"))),
    }
}

/// Whether the directory holds nothing but the bookkeeping files a
/// boot may leave behind (`.taguru.lock`, the replication record, a
/// staging file no rename published) and the `lost+found` an ext4 volume
/// is formatted with, as long as nothing was seen in it. A missing
/// directory is empty; anything else — one real file — is not.
fn essentially_empty(data_dir: &FsPath) -> io::Result<bool> {
    match std::fs::read_dir(data_dir) {
        Ok(entries) => crate::storage::holds_only(entries, |entry| {
            let name = entry.file_name();
            Ok(name == ".taguru.lock"
                || name == ship::REPLICATION_RECORD
                || name == SET_ASIDE_LOGS
                || is_staging_file(entry)?)
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

pub(crate) fn holds_data_files(data_dir: &FsPath) -> io::Result<bool> {
    for entry in std::fs::read_dir(data_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_file()
            && !is_staging_file(&entry)?
            && name != ".taguru.lock"
            && name != ship::REPLICATION_RECORD
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn remove_leftover_staging_files(data_dir: &FsPath) -> io::Result<()> {
    for entry in std::fs::read_dir(data_dir)? {
        let entry = entry?;
        if is_staging_file(&entry)?
            && let Err(error) = std::fs::remove_file(entry.path())
        {
            tracing::warn!(%error, file = %entry.path().display(), "could not remove a leftover staging file");
        }
    }
    Ok(())
}

fn lock_for_a_start(data_dir: &FsPath) -> io::Result<std::fs::File> {
    if !data_dir.try_exists()? {
        std::fs::create_dir_all(data_dir)?;
        crate::storage::fsync_parent_dir(data_dir)?;
    }
    crate::storage::lock_data_dir(data_dir)
}

fn is_staging_file(entry: &std::fs::DirEntry) -> io::Result<bool> {
    let named_as_staged = entry
        .path()
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(crate::storage::is_staging_extension);
    Ok(named_as_staged && entry.file_type()?.is_file())
}

/// What one shared-hydration pass did, for the boot log.
#[derive(Debug, Default)]
pub(crate) struct SharedReport {
    pub(crate) fetched: usize,
    pub(crate) reused: usize,
    pub(crate) removed: usize,
}

/// What one [`Hydrator::retarget`] touched — the replica tailer's
/// work list.
#[derive(Debug, Default)]
pub(crate) struct RetargetReport {
    /// Families whose local materialization no longer matches the new
    /// manifest (new families included), or that a reader already took
    /// past the previous manifest: re-hydrate, then drop any
    /// loaded copy so the next read serves the new bytes.
    pub(crate) stale: Vec<String>,
    /// Families the new manifest no longer carries: their files are
    /// gone from the lineage, so deregister them (each reported once).
    pub(crate) vanished: Vec<String>,
}

/// How a log lane treats local bytes beyond the manifest's shipped
/// extent. A writer-side cache keeps them (they are acknowledged
/// records this very directory appended, and WAL replay is their
/// normal recovery); a replica truncates them (it serves the shipped
/// stream and nothing else — a record the lineage cannot back must
/// not surface in reads, and the writer role is where such a tail
/// belongs).
#[derive(Debug, Clone, Copy)]
pub(crate) enum LanePolicy {
    KeepAckedTail,
    ShippedExact,
}

/// The manifest slice one `context` family occupies: what a fetch needs,
/// and what a retarget compares to decide staleness.
#[derive(Debug, Clone, PartialEq, Default)]
struct FamilySig {
    files: BTreeMap<String, ManifestFile>,
    lanes: BTreeMap<String, ManifestLane>,
}

impl FamilySig {
    fn of(manifest: &Manifest, stem: &str) -> Self {
        let mut sig = Self::default();
        for name in crate::registry::context_files(stem) {
            if let Some(file) = manifest.files.get(&name) {
                sig.files.insert(name, *file);
            } else if let Some(lane) = manifest.lanes.get(&name) {
                sig.lanes.insert(name, *lane);
            }
        }
        sig
    }

    fn names_with_the_logs_last(&self, stem: &str) -> Vec<String> {
        let mut names = crate::registry::context_files(stem).to_vec();
        names.sort_by_key(|name| {
            let is_a_log = ship::parent_snapshot_of(name).is_some();
            (is_a_log, self.files.get(name).map(|file| file.len))
        });
        names
    }

    fn lists(&self, name: &str) -> bool {
        self.files.contains_key(name) || self.lanes.contains_key(name)
    }

    fn identifies_content(&self) -> bool {
        self.files.values().all(ManifestFile::identifies_content)
    }
}

type SettledFile = (ManifestFile, FileSig, Option<ObjectStamp>);

#[derive(Debug)]
struct FamilyMoved {
    refreshed: Manifest,
}

impl std::fmt::Display for FamilyMoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the writer shipped newer files of this context meanwhile"
        )
    }
}

impl std::error::Error for FamilyMoved {}

fn image_name(stem: &str) -> String {
    format!("{stem}.ctx")
}

fn sidecar_name(stem: &str) -> String {
    format!("{stem}.meta.json")
}

/// Where one `context` family stands in this hydrator's current target.
#[derive(Debug, Clone, PartialEq)]
enum StemState {
    /// Not hydrated yet — first touch, the preload, the background
    /// fill, or the replica tailer will take it.
    Pending,
    /// Someone is hydrating it right now; wait, don't duplicate.
    InFlight,
    /// Locally materialized and verified (or reused) as this exact
    /// manifest slice — looked at again only if a retarget moves the
    /// slice out from under it.
    Done(FamilySig),
    /// Deleted or renamed away locally before hydration reached it —
    /// the bucket copy must NOT be re-materialized, or the vanished
    /// family would resurrect on the next boot. A later retarget may
    /// revive the stem if a newer manifest carries it again.
    Vetoed,
}

/// The generation a hydrator is currently materializing. The writer
/// path provisions it once at boot and never moves it; the replica
/// tailer swaps it on every manifest change ([`Hydrator::retarget`]).
/// `None` is a replica serving without a lineage yet — a virgin
/// bucket, or a cache booted while the bucket was unreachable — where
/// every local load passes through untouched until the first
/// successful poll provisions the target.
#[derive(Debug, Clone)]
struct Target {
    // Read back only by the test-only `Hydrator::generation()` accessor —
    // production code tracks the last *fully reconciled* generation via
    // `Tailer::manifest_stamp` instead (see that accessor's doc comment).
    #[allow(dead_code)]
    generation: u64,
    root: StorePath,
    manifest: Manifest,
}

impl Target {
    fn follow_family(&mut self, stem: &str, refreshed: &Manifest) {
        for name in crate::registry::context_files(stem) {
            self.manifest.files.remove(&name);
            self.manifest.lanes.remove(&name);
            if let Some(file) = refreshed.files.get(&name) {
                self.manifest.files.insert(name, *file);
            } else if let Some(lane) = refreshed.lanes.get(&name) {
                self.manifest.lanes.insert(name, *lane);
            }
        }
    }
}

#[derive(Debug)]
struct HydratorInner {
    target: Option<Target>,
    states: BTreeMap<String, StemState>,
    landed: BTreeSet<String>,
    moved_under_the_registry: BTreeSet<String>,
}

/// The lazy half of a bucket boot, shared by the registry (first
/// touch, the pinned preload), the background fill, the shipper
/// (whose manifest write gates on [`Hydrator::drained`]) — and, in
/// replica mode, the tailer, which re-aims the same machine at every
/// newer manifest the bucket grows.
#[derive(Debug)]
pub(crate) struct Hydrator {
    store: Arc<dyn ObjectStore>,
    data_dir: PathBuf,
    lane_policy: LanePolicy,
    // parking_lot, not std::sync: a panic while one of these is held
    // must not poison the lock and brick every cold-context load (and
    // the replica tailer) for the rest of the process (the same
    // reasoning as the registry — see Cargo.toml).
    inner: Mutex<HydratorInner>,
    settled: Condvar,
    /// Lanes last confirmed to match the manifest, by name — a
    /// [`FileSig`] that still matches the local file means the bytes
    /// this cached [`ManifestLane`] verified are still on disk, so a
    /// repeat call (a sibling file in the same family changed and
    /// re-queued the whole stem) can skip the read-and-CRC entirely.
    /// Only ever populated from a stat taken before that verification
    /// ran, so a miss costs at most one redundant check — never a
    /// false hit.
    lane_cache: Mutex<HashMap<String, (ManifestLane, FileSig)>>,
    /// [`Self::fetch_published_if_stale`]'s analog of `lane_cache`,
    /// same safety argument: the whole bucket shares one manifest, so
    /// any family's shipping activity re-triggers `hydrate_shared`
    /// over every shared file, most of which did not change.
    file_cache: Mutex<HashMap<String, SettledFile>>,
}

#[derive(Debug)]
struct AwaitsTheRegistry;

impl std::fmt::Display for AwaitsTheRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the writer shipped newer files of this context meanwhile, and its new sidecar \
             has not been read yet; it is hydrated again in the background"
        )
    }
}

impl std::error::Error for AwaitsTheRegistry {}

pub(crate) fn is_waiting_for_the_registry(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<AwaitsTheRegistry>())
}

const WORKER_PANICKED: &str = "the hydration worker panicked; the family will be retried";

const KEEPS_MOVING: &str =
    "the writer shipped newer files of this context each time it was hydrated";

fn on_a_worker<T: Send, F: Future<Output = io::Result<T>>>(
    task: impl FnOnce() -> F + Send,
) -> io::Result<T> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(task())
            })
            .join()
            // A worker panic must land in the caller's ordinary error arm
            // — re-panicking here would strand the stem InFlight forever,
            // deadlocking every thread parked on `settled` (a veto, a
            // coalescing touch, the fill).
            .unwrap_or_else(|_| Err(io::Error::other(WORKER_PANICKED)))
    })
}

fn landed_by_hydrate_shared(family_file: &str) -> bool {
    family_file.ends_with(".meta.json")
}

impl Hydrator {
    fn new(
        store: Arc<dyn ObjectStore>,
        generation: u64,
        root: StorePath,
        data_dir: PathBuf,
        manifest: Manifest,
        lane_policy: LanePolicy,
    ) -> Self {
        let states = manifest
            .files
            .keys()
            .filter_map(|name| name.strip_suffix(".ctx"))
            .map(|stem| (stem.to_string(), StemState::Pending))
            .collect();
        Self {
            store,
            data_dir,
            lane_policy,
            inner: Mutex::new(HydratorInner {
                target: Some(Target {
                    generation,
                    root,
                    manifest,
                }),
                states,
                landed: BTreeSet::new(),
                moved_under_the_registry: BTreeSet::new(),
            }),
            settled: Condvar::new(),
            lane_cache: Mutex::new(HashMap::new()),
            file_cache: Mutex::new(HashMap::new()),
        }
    }

    /// A hydrator with no lineage to materialize yet: every touch is a
    /// pass-through and local files serve as they are, until the first
    /// [`Self::retarget`] provisions a manifest. This is the replica's
    /// degraded boot (bucket unreachable, or nothing complete in it) —
    /// it exists so the load path's hydration hooks are in place from
    /// the very first request, not bolted on when the bucket appears.
    fn unprovisioned(
        store: Arc<dyn ObjectStore>,
        data_dir: PathBuf,
        lane_policy: LanePolicy,
    ) -> Self {
        Self {
            store,
            data_dir,
            lane_policy,
            inner: Mutex::new(HydratorInner {
                target: None,
                states: BTreeMap::new(),
                landed: BTreeSet::new(),
                moved_under_the_registry: BTreeSet::new(),
            }),
            settled: Condvar::new(),
            lane_cache: Mutex::new(HashMap::new()),
            file_cache: Mutex::new(HashMap::new()),
        }
    }

    /// The generation currently being materialized (`None` until a
    /// degraded replica boot first reaches its bucket). This is
    /// `retarget`'s pre-commit, not a completed hydration — a caller
    /// deciding whether a generation switch has been fully reconciled
    /// wants its own "last poll that finished cleanly" state instead
    /// (`Tailer::manifest_stamp`), since this can already show the new
    /// generation while a first attempt at it is still failing.
    #[cfg(test)]
    pub(crate) fn generation(&self) -> Option<u64> {
        let inner = self.inner.lock();
        inner.target.as_ref().map(|target| target.generation)
    }

    /// Every live `context` stem the current target carries, for boot's
    /// registry registration — the sidecar metas these describe are
    /// already local by the time boot runs ([`Self::hydrate_shared`]).
    /// A vetoed stem is not one: its family was deleted (boot's own
    /// deletion sweep vetoes before it unlinks), and registering it
    /// would bring the deleted context back.
    pub(crate) fn context_stems(&self) -> Vec<String> {
        self.inner
            .lock()
            .states
            .iter()
            .filter(|(_, state)| !matches!(state, StemState::Vetoed))
            .map(|(stem, _)| stem.clone())
            .collect()
    }

    pub(crate) fn shipped_lane(&self, name: &str) -> Option<ManifestLane> {
        let inner = self.inner.lock();
        inner.target.as_ref()?.manifest.lanes.get(name).copied()
    }

    /// Whether every family is settled (hydrated or vetoed): the
    /// shipper's gate for writing its own generation's manifest — a
    /// `complete` written earlier would crown a generation that lacks
    /// every family still waiting in the predecessor.
    pub(crate) fn drained(&self) -> bool {
        self.inner
            .lock()
            .states
            .values()
            .all(|state| matches!(state, StemState::Done(_) | StemState::Vetoed))
    }

    /// Marks a family off-limits before its local files are deleted:
    /// hydration must never re-materialize what the server just
    /// removed. Waits out an in-flight hydration first so the
    /// caller's deletion cannot interleave with a half-landed
    /// download. (Every caller's removal is unconditional once
    /// started — `AppState::delete` and the boot-time deletion sweep;
    /// renames stopped touching files when the stem became the id —
    /// so the veto has no undo any more.) A same-id recreate after the
    /// veto (`AppState::create_if_absent`: an import header, a derived
    /// id) needs none either: it writes its own local family, and a
    /// vetoed stem never fetches again, so no bucket copy of the
    /// deleted generation can land over the new one.
    fn veto(&self, stem: &str) -> io::Result<()> {
        let mut inner = self.inner.lock();
        while matches!(inner.states.get(stem), Some(StemState::InFlight)) {
            self.settled.wait(&mut inner);
        }
        if inner.states.contains_key(stem) {
            inner.states.insert(stem.to_string(), StemState::Vetoed);
            inner.landed.remove(stem);
            inner.moved_under_the_registry.remove(stem);
            return clear_hydrating_durably(&self.data_dir, stem);
        }
        Ok(())
    }

    /// Re-aims the hydrator at a newer manifest — the replica tailer's
    /// one verb. Families whose manifest slice moved (or that are new)
    /// go back to `Pending` and are reported as `stale`; families the
    /// new manifest no longer carries are vetoed and reported as
    /// `vanished`, exactly once. Waits out in-flight fetches first so
    /// nothing lands as `Done` against a target that just moved —
    /// fetches are bounded, and a poll-cadence caller can afford them.
    pub(crate) fn retarget(
        &self,
        generation: u64,
        root: StorePath,
        manifest: Manifest,
    ) -> RetargetReport {
        let mut report = RetargetReport::default();
        let mut inner = self.inner.lock();
        while inner
            .states
            .values()
            .any(|state| matches!(state, StemState::InFlight))
        {
            self.settled.wait(&mut inner);
        }
        let stems: BTreeSet<String> = manifest
            .files
            .keys()
            .filter_map(|name| name.strip_suffix(".ctx"))
            .map(str::to_string)
            .collect();
        let same_generation = inner
            .target
            .as_ref()
            .is_some_and(|target| target.generation == generation);
        let served_local_files = inner.target.is_none();
        for stem in &stems {
            if served_local_files && self.data_dir.join(format!("{stem}.ctx")).exists() {
                inner.landed.insert(stem.clone());
            }
            let sig = FamilySig::of(&manifest, stem);
            let registry_is_behind = inner.moved_under_the_registry.remove(stem);
            let fresh = !registry_is_behind
                && matches!(inner.states.get(stem), Some(StemState::Done(have)) if *have == sig)
                && (same_generation || sig.identifies_content());
            if !fresh {
                inner.states.insert(stem.clone(), StemState::Pending);
                report.stale.push(stem.clone());
            }
        }
        let inner = &mut *inner;
        for (stem, state) in inner.states.iter_mut() {
            if !stems.contains(stem) && !matches!(state, StemState::Vetoed) {
                *state = StemState::Vetoed;
                report.vanished.push(stem.clone());
                inner.landed.remove(stem);
                inner.moved_under_the_registry.remove(stem);
            }
        }
        // Every cached name came from some manifest's `files`/`lanes`
        // map (FamilySig::of and hydrate_shared draw from nowhere
        // else), so a name missing from THIS one is a stale entry —
        // a renamed or superseded file that will never be looked up
        // again — and would otherwise sit in these maps forever.
        self.lane_cache
            .lock()
            .retain(|name, _| manifest.lanes.contains_key(name));
        self.file_cache
            .lock()
            .retain(|name, _| manifest.files.contains_key(name));
        inner.target = Some(Target {
            generation,
            root,
            manifest,
        });
        report
    }

    /// Materializes one `context`'s family before its first load —
    /// synchronous, callable from any thread (each hydration runs on
    /// its own scoped worker thread with its own small runtime, so no
    /// caller ever block_on's inside an async worker). Families the
    /// manifest does not know (created after this boot) return
    /// immediately; concurrent callers of the same stem coalesce.
    pub(crate) fn ensure_context(&self, stem: &str) -> io::Result<()> {
        let mut inner = self.inner.lock();
        loop {
            match inner.states.get(stem) {
                None | Some(StemState::Done(_) | StemState::Vetoed) => return Ok(()),
                Some(StemState::InFlight) => self.settled.wait(&mut inner),
                Some(StemState::Pending) => break,
            }
        }
        if self.waits_for_the_registry(&inner, stem) {
            return Err(io::Error::other(AwaitsTheRegistry));
        }
        inner.states.insert(stem.to_string(), StemState::InFlight);
        drop(inner);

        let outcome = on_a_worker(|| self.land_family(stem))
            .and_then(|landed| clear_hydrating_durably(&self.data_dir, stem).map(|()| landed));

        let mut inner = self.inner.lock();
        let state = match &outcome {
            Ok((sig, (fetched, reused))) => {
                inner.landed.insert(stem.to_string());
                tracing::info!(stem, fetched, reused, "context family hydrated");
                StemState::Done(sig.clone())
            }
            Err(error) => {
                // Back to Pending: the next touch (or fill pass)
                // retries. The caller surfaces the error through the
                // same quarantine a failed local load uses.
                tracing::warn!(stem, %error, "context family hydration failed");
                StemState::Pending
            }
        };
        inner.states.insert(stem.to_string(), state);
        drop(inner);
        self.settled.notify_all();
        outcome.map(|_| ())
    }

    fn waits_for_the_registry(&self, inner: &HydratorInner, stem: &str) -> bool {
        self.registry_owns_sidecars() && inner.moved_under_the_registry.contains(stem)
    }

    fn registry_owns_sidecars(&self) -> bool {
        matches!(self.lane_policy, LanePolicy::KeepAckedTail)
    }

    fn owns_sidecars(&self) -> bool {
        !self.registry_owns_sidecars()
    }

    fn remove_unless_listed(&self, name: &str) -> io::Result<bool> {
        let inner = self.inner.lock();
        let target = inner.target.as_ref();
        if target.is_some_and(|target| lists(&target.manifest, name)) {
            return Ok(false);
        }
        remove_if_present(&self.data_dir.join(name))
    }

    fn slice_of(&self, stem: &str) -> (StorePath, FamilySig) {
        let inner = self.inner.lock();
        let target = inner
            .target
            .as_ref()
            .expect("a pending stem implies a provisioned target");
        (target.root.clone(), FamilySig::of(&target.manifest, stem))
    }

    fn clear_logs_without_a_successor(&self, stem: &str, refreshed: &Manifest) -> io::Result<()> {
        let (_, former) = self.slice_of(stem);
        let was_recreated = lost_a_log_or_snapshot(stem, |name| former.lists(name), refreshed);
        for log in crate::registry::context_files(stem) {
            if ship::parent_snapshot_of(&log).is_none() {
                continue;
            }
            let holds_records = |lane: &ManifestLane| lane.len > 0;
            let was_emptied = former.lanes.get(&log).is_some_and(holds_records)
                && !refreshed.lanes.get(&log).is_some_and(holds_records);
            let has_no_successor = was_recreated && !lists(refreshed, &log);
            if (was_emptied || has_no_successor) && self.data_dir.join(&log).try_exists()? {
                self.clear_log_for_replacement(&log)?;
            }
        }
        Ok(())
    }

    fn follow_family(&self, stem: &str, refreshed: &Manifest) -> io::Result<()> {
        if self.registry_owns_sidecars() {
            self.clear_logs_without_a_successor(stem, refreshed)?;
        }
        let mut inner = self.inner.lock();
        if let Some(target) = &mut inner.target {
            target.follow_family(stem, refreshed);
        }
        if self.owns_sidecars() {
            inner.moved_under_the_registry.insert(stem.to_string());
        }
        Ok(())
    }

    async fn land_family(&self, stem: &str) -> io::Result<(FamilySig, (usize, usize))> {
        for _ in 0..=FETCH_REFRESH_ROUNDS {
            let (root, sig) = self.slice_of(stem);
            let landed = async {
                if self.owns_sidecars() {
                    self.fetch_sidecar(stem, &root, &sig).await?;
                }
                self.hydrate_family(stem, &root, &sig).await
            };
            let FamilyMoved { refreshed } = match landed.await {
                Ok(counts) => return Ok((sig, counts)),
                Err(error) => error.downcast()?,
            };
            self.follow_family(stem, &refreshed)?;
            let sidecar = sidecar_name(stem);
            let sidecar_moved = !is_same_snapshot(
                sig.files.get(&sidecar).copied(),
                refreshed.files.get(&sidecar).copied(),
            );
            if sidecar_moved && self.registry_owns_sidecars() {
                let mut inner = self.inner.lock();
                inner.moved_under_the_registry.insert(stem.to_string());
                return Err(io::Error::other(AwaitsTheRegistry));
            }
        }
        Err(io::Error::other(KEEPS_MOVING))
    }

    async fn fetch_sidecar(
        &self,
        stem: &str,
        root: &StorePath,
        sig: &FamilySig,
    ) -> io::Result<bool> {
        let name = sidecar_name(stem);
        match sig.files.get(&name) {
            Some(expect) => self.fetch_published_if_stale(root, &name, *expect).await,
            None => Ok(false),
        }
    }

    async fn land_sidecar(&self, stem: &str) -> io::Result<bool> {
        for _ in 0..=FETCH_REFRESH_ROUNDS {
            let (root, sig) = self.slice_of(stem);
            let FamilyMoved { refreshed } = match self.fetch_sidecar(stem, &root, &sig).await {
                Ok(fetched) => return Ok(fetched),
                Err(error) => error.downcast()?,
            };
            self.follow_family(stem, &refreshed)?;
        }
        Err(io::Error::other(KEEPS_MOVING))
    }

    async fn land_shared_sidecar(&self, stem: &str) -> io::Result<bool> {
        let held = {
            let mut inner = self.inner.lock();
            while matches!(inner.states.get(stem), Some(StemState::InFlight)) {
                self.settled.wait(&mut inner);
            }
            let held = inner.states.insert(stem.to_string(), StemState::InFlight);
            held.unwrap_or(StemState::Pending)
        };
        let landed = std::panic::AssertUnwindSafe(self.land_sidecar(stem))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(io::Error::other(WORKER_PANICKED)));
        let (_, sig) = self.slice_of(stem);
        let state = match held {
            StemState::Done(have) if have != sig => StemState::Pending,
            held => held,
        };
        self.inner.lock().states.insert(stem.to_string(), state);
        self.settled.notify_all();
        landed
    }

    async fn shipped_sidecar(&self, stem: &str) -> io::Result<ShippedSidecar> {
        let name = sidecar_name(stem);
        let (root, mut sig) = self.slice_of(stem);
        let mut moved_to = None;
        let mut round = 0usize;
        let bytes = loop {
            let Some(expect) = sig.files.get(&name) else {
                break None;
            };
            let landed = recorded_sidecar(&self.data_dir, stem).flatten();
            let landed_content = landed
                .filter(|landed| landed.extent.is_same_content(expect))
                .and_then(|landed| landed.content);
            if let Some(content) = landed_content {
                break Some(content.into_bytes());
            }
            let error = match self.published_bytes(&root, &name, *expect).await {
                Ok(bytes) => break Some(bytes),
                Err(error) if is_unreadable(&error) => error,
                Err(error) => return Err(error),
            };
            let refreshed = self
                .refreshed_extent(&root, &name, round, error, |manifest| {
                    let still_ships = manifest.files.contains_key(&image_name(stem));
                    still_ships.then(|| manifest.clone())
                })
                .await?;
            if let Some(refreshed) = refreshed {
                sig = FamilySig::of(&refreshed, stem);
                moved_to = Some(refreshed);
            }
            round += 1;
        };
        Ok(ShippedSidecar { bytes, moved_to })
    }

    fn install_shipped_sidecar(&self, stem: &str, shipped: ShippedSidecar) -> io::Result<()> {
        if let Some(refreshed) = &shipped.moved_to {
            self.follow_family(stem, refreshed)?;
        }
        let Some(shipped) = shipped.bytes else {
            return Ok(());
        };
        let marker = recorded_sidecar(&self.data_dir, stem);
        let has_readable_marker = marker.is_some();
        let as_landed = sidecar_is_as_landed(&self.data_dir, stem);
        let mut former = marker.flatten();
        let landing = LandedSidecar::of(shipped.clone());
        let is_as_recorded = former
            .as_ref()
            .is_some_and(|former| former.extent.is_same_content(&landing.extent));
        let mut earlier_contents = Vec::new();
        if let Some(former) = &mut former {
            earlier_contents.extend(former.content.clone());
            earlier_contents.extend(former.replacements.clone());
            if !is_as_recorded {
                let replacement = landing.content.iter();
                let is_new = |content: &&String| !earlier_contents.contains(content);
                former
                    .replacements
                    .extend(replacement.filter(is_new).cloned());
                record_landed_sidecar(&self.data_dir, stem, Some(former))?;
            }
        }
        if !as_landed {
            crate::registry::merge_shipped_sidecar(
                &self.data_dir,
                stem,
                &earlier_contents,
                &shipped,
            )?;
        } else if !is_as_recorded {
            ship::write_restored_file(&self.data_dir, &sidecar_name(stem), &shipped)?;
        }
        if has_readable_marker && !is_as_recorded {
            record_landed_sidecar(&self.data_dir, stem, Some(&landing))?;
        }
        Ok(())
    }

    pub(crate) fn awaits_the_registry(&self, stem: &str) -> bool {
        self.waits_for_the_registry(&self.inner.lock(), stem)
    }

    pub(crate) fn may_still_move(&self, stem: &str) -> bool {
        self.registry_owns_sidecars() && !self.is_settled(stem)
    }

    pub(crate) fn fetch_moved_sidecar(
        &self,
        stem: &str,
    ) -> io::Result<impl FnOnce() -> io::Result<()>> {
        let shipped = on_a_worker(|| self.shipped_sidecar(stem))?;
        Ok(move || self.install_shipped_sidecar(stem, shipped))
    }

    pub(crate) fn note_registry_caught_up(&self, stem: &str) {
        self.inner.lock().moved_under_the_registry.remove(stem);
    }

    pub(crate) fn ensure_landed_once(&self, stem: &str) -> io::Result<()> {
        if self.inner.lock().landed.contains(stem) {
            return Ok(());
        }
        self.ensure_context(stem)
    }

    /// Whether `stem`'s files need no fetch any more: they landed, or no
    /// manifest this boot knows holds them.
    pub(crate) fn is_settled(&self, stem: &str) -> bool {
        !matches!(
            self.inner.lock().states.get(stem),
            Some(StemState::Pending | StemState::InFlight)
        )
    }

    /// Runs on two threads until every family settles, so that taking a
    /// moved sidecar over never waits for another family's download: whatever
    /// first touch and the preload have not reached yet, this does —
    /// so the window in which the bucket's only complete generation is
    /// the predecessor closes on its own, not only under traffic.
    /// Failures retry forever (a bucket outage ends someday); the
    /// threads exit when nothing is left to do.
    pub(crate) fn spawn_background_fill(
        self: &Arc<Self>,
        once_drained: impl FnOnce() + Send + 'static,
        reread_sidecar: impl Fn(&str) -> io::Result<()> + Send + Sync + 'static,
    ) {
        let spawn = |name: &str, work: Box<dyn FnOnce(&Self) + Send>| {
            let hydrator = Arc::clone(self);
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || work(&hydrator))
                .expect("spawning a hydration fill thread");
        };
        spawn(
            "taguru-hydrate",
            Box::new(move |hydrator| {
                let started = Instant::now();
                let is_fetchable = |has_moved: bool| !has_moved;
                hydrator.work_until_drained(is_fetchable, |stem| {
                    match hydrator.ensure_context(stem) {
                        Err(error) if is_waiting_for_the_registry(&error) => Ok(()),
                        landed => landed,
                    }
                });
                tracing::info!(
                    ms = started.elapsed().as_millis() as u64,
                    "background hydration complete — every family is local",
                );
                once_drained();
            }),
        );
        spawn(
            "taguru-takeover",
            Box::new(move |hydrator| {
                hydrator.work_until_drained(|has_moved| has_moved, reread_sidecar);
            }),
        );
    }

    fn work_until_drained(
        &self,
        is_owed: impl Fn(bool) -> bool,
        work: impl Fn(&str) -> io::Result<()> + Sync,
    ) {
        let mut failed_at: HashMap<String, Instant> = HashMap::new();
        while !self.drained() {
            let due: Vec<String> = {
                let inner = self.inner.lock();
                let pending = inner
                    .states
                    .iter()
                    .filter(|(_, state)| matches!(state, StemState::Pending));
                pending
                    .map(|(stem, _)| stem)
                    .filter(|stem| is_owed(self.waits_for_the_registry(&inner, stem)))
                    .filter(|stem| {
                        let failed_at = failed_at.get(*stem);
                        failed_at.is_none_or(|at| at.elapsed() >= FILL_RETRY)
                    })
                    .cloned()
                    .collect()
            };
            // In parallel, like the boot preload of pinned
            // contexts (`preload_pinned`): every family is an
            // independent fetch on its own scoped thread, and
            // `ensure_context` coalesces concurrent callers of
            // one stem — so N families cost about N/workers
            // fetch latencies, not N. This is the fill's whole
            // purpose (closing the window in which a bucket's
            // only complete generation is the predecessor's).
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1);
            let failed = crate::registry::parallel_map(due, workers, |stem| {
                work(&stem).is_err().then_some(stem)
            });
            let now = Instant::now();
            failed_at.extend(failed.into_iter().flatten().map(|stem| (stem, now)));
            if self.drained() {
                return;
            }
            // Not drained: retries pending after a failure, or
            // another caller is mid-family. Errors were logged
            // per family by ensure_context or the sidecar re-read.
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// The eager half, run once before boot and again by the replica
    /// tailer on every manifest change: land every non-family file
    /// (`groups`, the grant store, crash markers) plus every family's
    /// sidecar meta — everything enumeration and description need —
    /// and remove local files the manifest does not know (except a log
    /// that [`Self::settle_local_tails`] kept, with the markers of the
    /// imports it may hold half of), which in cache mode
    /// are relics of a lineage that moved on (a deleted
    /// `context`'s family, a superseded `group`) and would resurrect on
    /// scan if left behind. A no-op until a target is provisioned:
    /// with no manifest there is nothing to verify against, and
    /// removing files against an EMPTY one would wipe the very cache
    /// a degraded boot is serving.
    pub(crate) async fn hydrate_shared(&self) -> io::Result<SharedReport> {
        let Some((root, manifest)) = ({
            let inner = self.inner.lock();
            inner
                .target
                .as_ref()
                .map(|target| (target.root.clone(), target.manifest.clone()))
        }) else {
            return Ok(SharedReport::default());
        };
        let mut report = SharedReport::default();
        let family: BTreeSet<String> = manifest
            .files
            .keys()
            .filter_map(|name| name.strip_suffix(".ctx"))
            .flat_map(crate::registry::context_files)
            .collect();
        let beside_the_lineage = self.kept_local_tails(&manifest)?;
        for entry in std::fs::read_dir(&self.data_dir)? {
            let entry = entry?;
            let is_file = match entry.metadata() {
                Ok(metadata) => metadata.is_file(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => return Err(error),
            };
            if !is_file {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                // Not UTF-8, so it cannot be a manifest name (those are
                // JSON strings) — exactly the "bucket lineage does not
                // carry this" case the loop exists to clean up.
                tracing::info!(
                    file = %entry.path().display(),
                    "removing a local file the bucket lineage does not carry"
                );
                std::fs::remove_file(entry.path())?;
                report.removed += 1;
                continue;
            };
            if name == ".taguru.lock"
                || name == ship::REPLICATION_RECORD
                || beside_the_lineage.contains(&name)
            {
                continue;
            }
            if self.remove_unless_listed(&name)? {
                tracing::info!(
                    file = %name,
                    "removed a local file the bucket lineage does not carry"
                );
                report.removed += 1;
            }
        }
        for (name, expect) in &manifest.files {
            if family.contains(name) && !landed_by_hydrate_shared(name) {
                continue;
            }
            let fetched = match name.strip_suffix(".meta.json") {
                Some(stem) if family.contains(name) => self.land_shared_sidecar(stem).await?,
                _ => self.fetch_published_if_stale(&root, name, *expect).await?,
            };
            match fetched {
                true => report.fetched += 1,
                false => report.reused += 1,
            }
        }
        Ok(report)
    }

    fn holds_a_local_log(&self) -> io::Result<bool> {
        for stem in self.context_stems() {
            for name in crate::registry::context_files(&stem) {
                if ship::parent_snapshot_of(&name).is_some()
                    && local_extent(&self.data_dir.join(&name))?.is_some_and(|log| log.len > 0)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn kept_local_tails(&self, manifest: &Manifest) -> io::Result<BTreeSet<String>> {
        let mut kept = BTreeSet::new();
        if matches!(self.lane_policy, LanePolicy::ShippedExact) {
            return Ok(kept);
        }
        for stem in self.context_stems() {
            for log in crate::registry::context_files(&stem) {
                if shipped_log_len(manifest, &log) == Some(0)
                    && local_extent(&self.data_dir.join(&log))?.is_some_and(|log| log.len > 0)
                {
                    let unfinished_imports =
                        crate::registry::import_marker_paths(&self.data_dir, &stem);
                    kept.extend(
                        unfinished_imports
                            .iter()
                            .filter_map(|path| path.file_name()?.to_str())
                            .map(str::to_string),
                    );
                    kept.insert(log);
                }
            }
        }
        Ok(kept)
    }

    async fn settle_local_tails(&self, last: &LastShipment<'_>) -> io::Result<()> {
        let (root, manifest) = {
            let inner = self.inner.lock();
            let target = inner
                .target
                .as_ref()
                .expect("a writer's hydrator is provisioned at construction");
            (target.root.clone(), target.manifest.clone())
        };
        for stem in self.context_stems() {
            for lane in crate::registry::context_files(&stem) {
                if shipped_log_len(&manifest, &lane) == Some(0)
                    && local_extent(&self.data_dir.join(&lane))?.is_some_and(|log| log.len > 0)
                    && !self.keeps_tail(&root, &manifest, &lane, last).await?
                {
                    set_log_aside(&self.data_dir, &lane)?;
                }
            }
        }
        Ok(())
    }

    async fn keeps_tail(
        &self,
        root: &StorePath,
        manifest: &Manifest,
        lane: &str,
        last: &LastShipment<'_>,
    ) -> io::Result<bool> {
        let snapshot =
            ship::parent_snapshot_of(lane).expect("lane names always carry a wal suffix");
        let listed = manifest.lanes.contains_key(lane);
        if !listed && !last.vouches_for_unlisted(lane, manifest).await? {
            return Ok(false);
        }
        let mut published = manifest.files.get(&snapshot).copied();
        let mut round = 0usize;
        loop {
            let error = match self
                .continues_lineage(root, &snapshot, published, lane, last)
                .await
            {
                Err(error) if is_unreadable(&error) => error,
                Ok(true) if !listed => return self.replays_over_local_snapshot(&snapshot, lane),
                outcome => return outcome,
            };
            let refreshed = self
                .refreshed_extent(root, &snapshot, round, error, |manifest| {
                    let len = shipped_log_len(manifest, lane)?;
                    let still_as_judged = manifest.lanes.contains_key(lane) == listed;
                    still_as_judged.then(|| (len, manifest.files.get(&snapshot).copied()))
                })
                .await;
            match if_readable(refreshed)? {
                Some(Some((0, moved))) => published = moved,
                Some(None) => {}
                Some(Some(_)) | None => return Ok(false),
            }
            round += 1;
        }
    }

    fn replays_over_local_snapshot(&self, snapshot: &str, log: &str) -> io::Result<bool> {
        let watermark = match std::fs::read(self.data_dir.join(snapshot)) {
            Ok(bytes) => snapshot_watermark(snapshot, &bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Some(0),
            Err(error) => return Err(error),
        };
        let log = std::fs::read(self.data_dir.join(log))?;
        Ok(watermark.is_some_and(|watermark| log_continues_from(&log, watermark)))
    }

    async fn continues_lineage(
        &self,
        root: &StorePath,
        snapshot: &str,
        published: Option<ManifestFile>,
        lane: &str,
        last: &LastShipment<'_>,
    ) -> io::Result<bool> {
        let landed = self.data_dir.join(snapshot);
        let lineage = self.identified(root, snapshot, published).await?;
        if is_same_snapshot(local_extent(&landed)?, lineage) {
            return Ok(true);
        }
        let Some(last) = last.get().await? else {
            return Ok(false);
        };
        if shipped_log_len(&last.manifest, lane) != Some(0) {
            return Ok(false);
        }
        let then = last.manifest.files.get(snapshot).copied();
        let then = if_readable(self.identified(&last.root, snapshot, then).await)?;
        if !then.is_some_and(|then| is_same_snapshot(then, lineage)) {
            return Ok(false);
        }
        let (bytes, watermark) = match lineage {
            Some(expect) => {
                let bytes = self.published_bytes(root, snapshot, expect).await?;
                let Some(watermark) = snapshot_watermark(snapshot, &bytes) else {
                    return Ok(false);
                };
                (Some(bytes), watermark)
            }
            None => (None, 0),
        };
        let log = std::fs::read(self.data_dir.join(lane))?;
        if !log_continues_from(&log, watermark) {
            return Ok(false);
        }
        match bytes {
            Some(bytes) => ship::write_restored_file(&self.data_dir, snapshot, &bytes)?,
            None => {
                crate::storage::remove_persisted_file(&landed)?;
                crate::storage::fsync_parent_dir(&landed)?;
            }
        }
        Ok(true)
    }

    fn release_log_over(&self, snapshot: &str, replacement: &[u8]) -> io::Result<()> {
        let Some(log) = log_over(snapshot) else {
            return Ok(());
        };
        let shipped_empty = self
            .inner
            .lock()
            .target
            .as_ref()
            .is_some_and(|target| shipped_log_len(&target.manifest, &log) == Some(0));
        let judged = shipped_empty && matches!(self.lane_policy, LanePolicy::KeepAckedTail);
        if judged
            && local_extent(&self.data_dir.join(&log))?.is_some_and(|log| log.len > 0)
            && !std::fs::read(self.data_dir.join(snapshot)).is_ok_and(|local| local == replacement)
        {
            self.clear_log_for_replacement(&log)?;
        }
        Ok(())
    }

    async fn identified(
        &self,
        root: &StorePath,
        name: &str,
        published: Option<ManifestFile>,
    ) -> io::Result<Option<ManifestFile>> {
        match published {
            Some(extent) if !extent.identifies_content() => {
                let bytes = self.published_bytes(root, name, extent).await?;
                Ok(Some(ManifestFile {
                    upload: extent.upload,
                    ..ManifestFile::of(&bytes)
                }))
            }
            settled => Ok(settled),
        }
    }

    async fn published_bytes(
        &self,
        root: &StorePath,
        name: &str,
        expect: ManifestFile,
    ) -> io::Result<Vec<u8>> {
        let key = expect.key(root, name);
        let bytes = ship::fetch(self.store.as_ref(), &key).await?;
        ship::verify_file_bytes(name, &bytes, expect)?;
        Ok(bytes)
    }

    async fn catch_up_owed_family(&self, stem: &str) -> io::Result<()> {
        let shipped = self.shipped_sidecar(stem).await?;
        self.install_shipped_sidecar(stem, shipped)?;
        let (_, sig) = self.slice_of(stem);
        self.remove_unlisted_snapshots(stem, &sig)?;
        self.remove_unlisted_logs(stem, &sig)
    }

    fn remove_unlisted_snapshots(&self, stem: &str, sig: &FamilySig) -> io::Result<()> {
        for name in crate::registry::context_files(stem) {
            let is_a_log = ship::parent_snapshot_of(&name).is_some();
            if !is_a_log && !landed_by_hydrate_shared(&name) && !sig.files.contains_key(&name) {
                remove_if_present(&self.data_dir.join(&name))?;
            }
        }
        Ok(())
    }

    fn remove_unlisted_logs(&self, stem: &str, sig: &FamilySig) -> io::Result<()> {
        for name in crate::registry::context_files(stem) {
            let is_a_log = ship::parent_snapshot_of(&name).is_some();
            let holds_no_local_work = self.owns_sidecars() || self.is_shipped_copy(&name);
            if is_a_log && holds_no_local_work && !sig.lanes.contains_key(&name) {
                remove_if_present(&self.data_dir.join(&name))?;
            }
        }
        Ok(())
    }

    fn is_shipped_copy(&self, log: &str) -> bool {
        let Ok(on_disk) = std::fs::metadata(self.data_dir.join(log)) else {
            return false;
        };
        let landed = self.lane_cache.lock().get(log).copied();
        landed.is_some_and(|(lane, sig)| sig == FileSig::of(&on_disk) && lane.len == on_disk.len())
    }

    fn clear_log_for_replacement(&self, name: &str) -> io::Result<()> {
        match self.is_shipped_copy(name) {
            true => crate::storage::remove_persisted_file(self.data_dir.join(name)),
            false => set_log_aside(&self.data_dir, name),
        }
    }

    /// One family, verified file by file against the snapshot's slice:
    /// bytes that already match are reused in place, the rest are
    /// fetched. Returns (fetched, reused).
    async fn hydrate_family(
        &self,
        stem: &str,
        root: &StorePath,
        sig: &FamilySig,
    ) -> io::Result<(usize, usize)> {
        let mut fetched = 0usize;
        let mut reused = 0usize;
        self.remove_unlisted_snapshots(stem, sig)?;
        for name in sig.names_with_the_logs_last(stem) {
            if landed_by_hydrate_shared(&name) {
                continue;
            }
            let landed = if let Some(expect) = sig.files.get(&name) {
                self.fetch_published_if_stale(root, &name, *expect).await?
            } else if let Some(lane) = sig.lanes.get(&name) {
                self.fetch_lane_if_stale(root, &name, *lane).await?
            } else {
                continue;
            };
            match landed {
                true => fetched += 1,
                false => reused += 1,
            }
        }
        self.remove_unlisted_logs(stem, sig)?;
        Ok((fetched, reused))
    }

    async fn fetch_published_if_stale(
        &self,
        root: &StorePath,
        name: &str,
        expect: ManifestFile,
    ) -> io::Result<bool> {
        let path = self.data_dir.join(name);
        // Pre-read stat, same reasoning as fetch_lane_if_stale's: a
        // miss just falls through to the read-and-CRC check already
        // below, so it costs at most one redundant pass.
        let pre_stat = std::fs::metadata(&path).ok().map(|meta| FileSig::of(&meta));
        if let Some(sig) = pre_stat {
            let cached = self.file_cache.lock().get(name).cloned();
            if let Some((settled, settled_sig, object)) = cached
                && (settled, settled_sig) == (expect, sig)
                && (expect.identifies_content()
                    || object.is_some()
                        && head_stamp(&self.store, &expect.key(root, name)).await? == object)
            {
                return Ok(false);
            }
        }
        let mut expect = expect;
        for round in 0..=FETCH_REFRESH_ROUNDS {
            if let Ok(local) = std::fs::read(&path)
                && local.len() as u64 == expect.len
                && expect.is_same_content(&ManifestFile::of(&local))
            {
                // This branch only ever reads, so the pre-read stat
                // still describes what is on disk: cache it against
                // this target so the next hydrate_shared pass (any
                // OTHER family's shipping activity re-triggers one,
                // since the whole bucket shares a manifest) can skip
                // straight past an unrelated, unchanged file.
                if let Some(sig) = pre_stat {
                    self.file_cache
                        .lock()
                        .insert(name.to_string(), (expect, sig, None));
                }
                return Ok(false);
            }
            let key = expect.key(root, name);
            let attempt = async {
                let object = match expect.identifies_content() {
                    true => None,
                    false => head_stamp(&self.store, &key).await?,
                };
                let bytes = ship::fetch(self.store.as_ref(), &key).await?;
                ship::verify_file_bytes(name, &bytes, expect)?;
                Ok::<_, io::Error>((bytes, object))
            }
            .await;
            match attempt {
                Ok((bytes, object)) => {
                    self.release_log_over(name, &bytes)?;
                    ship::write_restored_file(&self.data_dir, name, &bytes)?;
                    // Post-write stat, not the pre-fetch one above: the
                    // atomic rename just gave this file a new mtime/ino.
                    if let Some(sig) = std::fs::metadata(&path).ok().map(|meta| FileSig::of(&meta))
                    {
                        self.file_cache
                            .lock()
                            .insert(name.to_string(), (expect, sig, object));
                    }
                    return Ok(true);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::NotFound
                    ) =>
                {
                    if let Some(refreshed) = self
                        .refreshed_extent(root, name, round, error, |manifest| {
                            self.refreshed_entry(name, manifest, manifest.files.get(name))
                        })
                        .await?
                    {
                        expect = refreshed.map_err(io::Error::other)?;
                    }
                }
                // Anything else (a permission error, a transport
                // failure `ship::fetch` collapsed to `Other`, ...) is
                // not the lineage moving mid-hydration — the SAME
                // selection `fetch_lane_if_stale` already applies —
                // so it is not worth 4 rounds of paced manifest
                // re-reads (~600ms) before surfacing.
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other(KEEPS_MOVING))
    }

    fn refreshed_entry<T: Copy>(
        &self,
        name: &str,
        refreshed: &Manifest,
        entry: Option<&T>,
    ) -> Option<Result<T, FamilyMoved>> {
        let stem = ship::family_stem(name);
        let image = image_name(stem);
        let (_, sig) = self.slice_of(stem);
        let of_a_family = sig.files.contains_key(&image)
            && crate::registry::context_files(stem).contains(&name.to_string());
        if !of_a_family {
            return entry.copied().map(Ok);
        }
        if !refreshed.files.contains_key(&image) {
            return None;
        }
        match entry {
            Some(entry) if FamilySig::of(refreshed, stem) == sig => Some(Ok(*entry)),
            _ => Some(Err(FamilyMoved {
                refreshed: refreshed.clone(),
            })),
        }
    }

    async fn refreshed_extent<T>(
        &self,
        root: &StorePath,
        name: &str,
        round: usize,
        error: io::Error,
        extent_of: impl Fn(&ship::Manifest) -> Option<T>,
    ) -> io::Result<Option<T>> {
        if round >= FETCH_REFRESH_ROUNDS {
            return Err(error);
        }
        tokio::time::sleep(FETCH_REFRESH_PAUSE).await;
        match ship::read_manifest(self.store.as_ref(), root).await {
            Ok(Some(manifest)) => match extent_of(&manifest) {
                Some(extent) => {
                    tracing::info!(
                        file = %name,
                        round,
                        "bucket object moved past the manifest snapshot; retrying \
                         against the refreshed manifest — a live writer shipped \
                         mid-hydration",
                    );
                    Ok(Some(extent))
                }
                // Vanished from the lineage: nothing newer to verify
                // against — surface the original mismatch.
                None => Err(error),
            },
            // A pre-manifest (empty) marker cannot re-verify anything.
            Ok(None) => Err(error),
            // A transient manifest read failure spends the round; the
            // next attempt re-fetches under the extent it already had.
            Err(read_error) => {
                tracing::debug!(
                    file = %name,
                    error = %read_error,
                    "manifest re-read failed while arbitrating a mismatch; retrying",
                );
                Ok(None)
            }
        }
    }

    /// A log lane reuses the local file iff the manifest's shipped
    /// extent is literally its prefix — the same arithmetic the
    /// shipping cursor lives by. What happens to a LONGER matching
    /// file is the [`LanePolicy`]: a writer-side cache keeps the tail
    /// (acknowledged records this very directory appended beyond the
    /// shipped stream — a crash before they shipped — recovered by
    /// WAL replay as ever), a replica truncates it to the shipped
    /// extent. A diverged or shorter file is refetched whole; a
    /// writer-side cache first moves a diverged one to
    /// [`SET_ASIDE_LOGS`], because its tail exists nowhere else
    /// (an exact copy of what the bucket shipped earlier has none, and is
    /// replaced).
    async fn fetch_lane_if_stale(
        &self,
        root: &StorePath,
        name: &str,
        lane: ManifestLane,
    ) -> io::Result<bool> {
        let path = self.data_dir.join(name);
        // Taken before the read below, exactly like ship_lane's
        // pre-read stat: a miss (file touched since, or first sight of
        // this lane) just falls through to the read-and-CRC check that
        // already ran unconditionally, so it can only cost one
        // redundant pass, never a false "already matches".
        let pre_stat = std::fs::metadata(&path).ok().map(|meta| FileSig::of(&meta));
        if let Some(sig) = pre_stat {
            let cached = self.lane_cache.lock().get(name).copied();
            if cached == Some((lane, sig)) {
                return Ok(false);
            }
        }
        let mut lane = lane;
        for round in 0..=FETCH_REFRESH_ROUNDS {
            let local = match std::fs::read(&path) {
                Ok(local) => {
                    let shipped = lane.len as usize;
                    if local.len() >= shipped
                        && crate::crc32c::crc32c(&local[..shipped]) == lane.crc
                    {
                        let truncated = local.len() > shipped
                            && (matches!(self.lane_policy, LanePolicy::ShippedExact)
                                || self.is_shipped_copy(name));
                        if truncated {
                            tracing::info!(
                                lane = %name,
                                kept = shipped,
                                dropped = local.len() - shipped,
                                "truncating a local log tail that the lineage does not carry and \
                                 that this server did not write",
                            );
                            let file = std::fs::OpenOptions::new().write(true).open(&path)?;
                            file.set_len(lane.len)?;
                            file.sync_all()?;
                        } else if let Some(sig) = pre_stat {
                            // Unmodified by this call, so the pre-read
                            // stat still describes it: cache it against
                            // this lane target so a sibling file's
                            // change elsewhere in the family doesn't
                            // force this unrelated, unchanged lane
                            // through another read-and-CRC pass.
                            self.lane_cache.lock().insert(name.to_string(), (lane, sig));
                        }
                        return Ok(false);
                    }
                    if local.len() < shipped {
                        // The replica's steady tailing beat, not an
                        // anomaly: the shipped stream grew past the local
                        // copy (or, rarely, the local bytes diverged
                        // within it — indistinguishable without the
                        // download, identical remedy). Nothing beyond the
                        // shipped extent exists locally, so nothing is
                        // discarded; the refetch is bounded by the lane's
                        // size, which the writer's flush cadence resets.
                        tracing::debug!(
                            lane = %name,
                            local = local.len(),
                            shipped,
                            "shipped stream is ahead of the local log; fetching the lane",
                        );
                    } else if !local.is_empty() {
                        tracing::warn!(
                            lane = %name,
                            "local log diverged from the bucket lineage; refetching",
                        );
                    }
                    local
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(error) => return Err(error),
            };
            // Fetch + record verification as one attempt: a lane
            // replaced under the reader (the writer's flush resets the
            // series) can surface as a missing segment, an extent
            // mismatch, or torn record framing — all the same story,
            // arbitrated by [`Self::refreshed_extent`] exactly like a
            // published file's.
            let attempt = async {
                let assembled = ship::fetch_lane(self.store.as_ref(), root, name, lane).await?;
                // The same record-by-record verification restore runs:
                // rot must refuse loudly, not replay quietly.
                crate::wal::shippable_records(&assembled).map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("lane {name} series {}: {error}", lane.series),
                    )
                })?;
                Ok::<Vec<u8>, io::Error>(assembled)
            }
            .await;
            match attempt {
                Ok(assembled) => {
                    if matches!(self.lane_policy, LanePolicy::KeepAckedTail)
                        && has_diverged(&local, &assembled)
                    {
                        self.clear_log_for_replacement(name)?;
                    }
                    crate::storage::write_atomic(&path, &assembled)?;
                    // Post-write stat, not the pre-read one above: the
                    // atomic rename just gave this file a new mtime/ino.
                    if let Some(sig) = std::fs::metadata(&path).ok().map(|meta| FileSig::of(&meta))
                    {
                        self.lane_cache.lock().insert(name.to_string(), (lane, sig));
                    }
                    return Ok(true);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::NotFound
                    ) =>
                {
                    if let Some(refreshed) = self
                        .refreshed_extent(root, name, round, error, |manifest| {
                            self.refreshed_entry(name, manifest, manifest.lanes.get(name))
                        })
                        .await?
                    {
                        lane = refreshed.map_err(io::Error::other)?;
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other(KEEPS_MOVING))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::AppState;
    use crate::ship::test_support::{
        published_key, published_path, rewrite_as_a_pre_1277_generation,
    };
    use crate::ship::{ShipProgress, Shipper};
    use crate::wal::{self, WalOp};

    /// Two writes inside one store-clock second share `last_modified`;
    /// the stamp must still tell them apart by ETag (the replica
    /// tailer's short-circuit compares these stamps).
    #[tokio::test]
    async fn head_stamp_distinguishes_same_second_rewrites_by_e_tag() {
        use object_store::{ObjectStoreExt, PutPayload};
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let key = StorePath::from("gen-1/complete");
        store
            .put(&key, PutPayload::from_static(b"a"))
            .await
            .unwrap();
        let first = head_stamp(&store, &key).await.unwrap().unwrap();
        store
            .put(&key, PutPayload::from_static(b"b"))
            .await
            .unwrap();
        let second = head_stamp(&store, &key).await.unwrap().unwrap();
        assert!(first.e_tag.is_some(), "the fake must report an ETag");
        // Pin the timestamps equal, as a 1s-granular cloud store would.
        let second = ObjectStamp {
            modified: first.modified,
            ..second
        };
        assert_ne!(first, second);
        assert!(
            head_stamp(&store, &StorePath::from("absent"))
                .await
                .unwrap()
                .is_none()
        );
    }

    /// The hand-laid fixture families' ids: canonical context ids, the
    /// only stem shape a boot registers (ADR 0045). Their sidecars keep
    /// the display names `ctx_a`, `ctx_b`, … the assertions read.
    const CTX_A: &str = "00000000-0000-4000-8000-00000000000a";
    const CTX_B: &str = "00000000-0000-4000-8000-00000000000b";
    const CTX_C: &str = "00000000-0000-4000-8000-00000000000c";
    const CTX_D: &str = "00000000-0000-4000-8000-00000000000d";

    /// A fixture family's sidecar as a writer of this build lays it.
    fn meta_json(stem: &str, name: &str, description: &str) -> String {
        format!(r#"{{"id":"{stem}","name":"{name}","description":"{description}","pinned":false}}"#)
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("taguru-hydrate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn local_store(bucket: &FsPath) -> Arc<dyn ObjectStore> {
        Arc::new(object_store::local::LocalFileSystem::new_with_prefix(bucket).unwrap())
    }

    fn unreachable_store(tag: &str) -> (Arc<dyn ObjectStore>, PathBuf) {
        let path = scratch(tag);
        let store = local_store(&path);
        std::fs::remove_dir_all(&path).unwrap();
        std::fs::write(&path, b"not a directory").unwrap();
        (store, path)
    }

    fn associate(subject: &str) -> WalOp {
        WalOp::Associate(crate::registry::AssocOp {
            subject: subject.to_string(),
            label: "好き".to_string(),
            object: "りんご".to_string(),
            weight: 1.0,
            source: None,
            paragraph: None,
        })
    }

    fn ino(path: &FsPath) -> u64 {
        std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(path).unwrap())
    }

    /// [`FamilySig::of`] reads [`crate::registry::context_files`] to
    /// decide what belongs to one `context`'s family — this pins that
    /// the schema file (`{stem}.schema.json`, ADR 0009's #379) is
    /// picked up the same way every other family member is, so a
    /// `context` whose schema changed on the writer is recognized as
    /// stale by a replica's retarget diff. No ship/hydrate machinery
    /// needed: a hand-built [`Manifest`] is enough to exercise the
    /// pure comparison.
    #[test]
    fn family_sig_picks_up_the_schema_file_from_the_manifest() {
        let mut manifest = Manifest::default();
        let schema_name = crate::registry::context_files("sake")
            .into_iter()
            .find(|name| name.ends_with("sake.schema.json"))
            .unwrap();
        manifest.files.insert(
            schema_name.clone(),
            ManifestFile {
                len: 42,
                crc: 7,
                ..ManifestFile::default()
            },
        );
        // A file this context's family does NOT own must not leak in —
        // proves the loop filters by `context_files`, not "everything
        // the manifest happens to carry."
        manifest.files.insert(
            "other.schema.json".to_string(),
            ManifestFile {
                len: 1,
                crc: 1,
                ..ManifestFile::default()
            },
        );

        let sig = FamilySig::of(&manifest, "sake");
        assert_eq!(
            sig.files.get(&schema_name),
            Some(&ManifestFile {
                len: 42,
                crc: 7,
                ..ManifestFile::default()
            })
        );
        assert_eq!(
            sig.files.len(),
            1,
            "{:?}",
            sig.files.keys().collect::<Vec<_>>()
        );
    }

    /// `entry_passages`'s own hydrate-on-first-touch hook
    /// (`registry.rs`) has no test — the ordinary quarantine/reload
    /// path (`passages.rs`'s `a_failed_passage_load_is_quarantined_like_the_image`)
    /// boots without a hydrator, so it never reaches this branch. Same
    /// no-store-machinery-needed trick as the manifest-stem test
    /// above: a manifest naming a stem the bucket never actually
    /// shipped anything for makes the real fetch fail deterministically.
    #[test]
    fn entry_passages_first_touch_reports_a_hydrate_failure() {
        let bucket = scratch("passages-hydrate-fail-bucket");
        let target = scratch("passages-hydrate-fail-target");
        let mut manifest = Manifest::default();
        manifest.files.insert(
            format!("{CTX_A}.ctx"),
            ManifestFile {
                len: 1,
                crc: 1,
                ..ManifestFile::default()
            },
        );

        let hydrator = Arc::new(Hydrator::new(
            local_store(&bucket),
            1,
            StorePath::default(),
            target.clone(),
            manifest,
            LanePolicy::KeepAckedTail,
        ));

        let state = AppState::boot_with(
            target.clone(),
            usize::MAX,
            None,
            crate::registry::BootOptions {
                hydrator: Some(Arc::clone(&hydrator)),
                ..crate::registry::BootOptions::default()
            },
        )
        .unwrap();

        // CTX_A is registered cold from the manifest's own stem
        // (boot's hydrator-registration loop), but the bucket never
        // actually shipped anything for it — the first passages touch
        // must fail hydrating rather than treat a missing local file
        // as "empty".
        let outcome = state
            .source_effective_times(CTX_A)
            .expect("the manifest-registered stem must exist");
        assert!(
            outcome.is_err(),
            "a hydrate failure on the first passages touch must \
             surface as Err, not read as an empty context"
        );

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// `ensure_hot`'s own hydrate-on-first-load hook
    /// (`registry.rs:2840-2847`) has no test — the `Hydrator` unit
    /// tests elsewhere in this file exercise `hydrate_shared`/
    /// `ensure_context` directly, never through a graph read/write
    /// that reaches `ensure_hot`. Same manifest-stem trick as the
    /// passages-touch test above, aimed at a graph read instead.
    #[test]
    fn ensure_hot_reports_a_hydrate_failure_on_first_graph_touch() {
        let bucket = scratch("ensure-hot-hydrate-fail-bucket");
        let target = scratch("ensure-hot-hydrate-fail-target");
        let mut manifest = Manifest::default();
        manifest.files.insert(
            format!("{CTX_A}.ctx"),
            ManifestFile {
                len: 1,
                crc: 1,
                ..ManifestFile::default()
            },
        );

        let hydrator = Arc::new(Hydrator::new(
            local_store(&bucket),
            1,
            StorePath::default(),
            target.clone(),
            manifest,
            LanePolicy::KeepAckedTail,
        ));

        let state = AppState::boot_with(
            target.clone(),
            usize::MAX,
            None,
            crate::registry::BootOptions {
                hydrator: Some(Arc::clone(&hydrator)),
                ..crate::registry::BootOptions::default()
            },
        )
        .unwrap();

        let error = state
            .read_context(CTX_A, |context| context.association_count())
            .unwrap_err();
        assert!(
            matches!(error, crate::registry::AccessError::Load(_)),
            "a hydrate failure on first graph touch must surface as a \
             Load error, not read as an empty context: {error:?}"
        );

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// The boot-time hydrator manifest registration loop reads each
    /// stem's display name from its sidecar meta (ADR 0045: the stem
    /// is the id and encodes nothing). No ship/hydrate machinery
    /// needed, same as the test above: `Hydrator::new` only reads the
    /// manifest's own `.ctx` keys to seed `context_stems()`, so a
    /// hand-built manifest plus one hand-planted sidecar covers both
    /// the named case and the sidecar-not-yet-local fallback.
    #[test]
    fn hydrator_registration_reads_the_name_from_the_sidecar_and_falls_back_to_the_stem() {
        let bucket = scratch("stem-name-bucket");
        let target = scratch("stem-name-target");
        let mut manifest = Manifest::default();
        manifest.files.insert(
            format!("{CTX_A}.ctx"),
            ManifestFile {
                len: 1,
                crc: 1,
                ..ManifestFile::default()
            },
        );
        manifest.files.insert(
            format!("{CTX_B}.ctx"),
            ManifestFile {
                len: 1,
                crc: 1,
                ..ManifestFile::default()
            },
        );
        // The shared hydration pass normally lands every sidecar meta
        // before registration; plant CTX_A's by hand. CTX_B has none —
        // the degraded posture — and must fall back to its stem.
        std::fs::write(
            target.join(format!("{CTX_A}.meta.json")),
            meta_json(CTX_A, "sake", "d"),
        )
        .unwrap();

        let hydrator = Arc::new(Hydrator::new(
            local_store(&bucket),
            1,
            StorePath::default(),
            target.clone(),
            manifest,
            LanePolicy::KeepAckedTail,
        ));

        let state = AppState::boot_with(
            target.clone(),
            usize::MAX,
            None,
            crate::registry::BootOptions {
                hydrator: Some(Arc::clone(&hydrator)),
                ..crate::registry::BootOptions::default()
            },
        )
        .unwrap();

        assert!(
            state.directory_entry("sake").is_some(),
            "the display name comes from the sidecar, never the stem"
        );
        assert!(
            state.directory_entry(CTX_A).is_none(),
            "the stem is an id, not a name"
        );
        assert!(
            state.directory_entry(CTX_B).is_some(),
            "a stem with no sidecar yet registers under the stem as a display fallback"
        );
        assert_eq!(state.context_count(), 2);

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// Rewinds a bucket object's `last_modified` (LocalFileSystem
    /// reads the file's mtime), to age a claim past the guard's grace.
    fn age(path: &FsPath, secs: u64) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(SystemTime::now() - Duration::from_secs(secs + 1)),
        )
        .unwrap();
    }

    /// Ships one hand-laid family into a fresh file:// bucket with the
    /// real shipper — generation 1, manifest written — optionally
    /// retiring the generation the way a graceful stop does.
    async fn shipped_bucket(tag: &str, retire: bool) -> (PathBuf, PathBuf) {
        let writer = scratch(&format!("{tag}-writer"));
        let bucket = ship_ctx_a(tag, &writer, retire).await;
        (bucket, writer)
    }

    async fn ship_ctx_a(tag: &str, writer: &FsPath, retire: bool) -> PathBuf {
        let bucket = scratch(&format!("{tag}-bucket"));
        std::fs::write(writer.join(format!("{CTX_A}.ctx")), b"image-v1").unwrap();
        std::fs::write(
            writer.join(format!("{CTX_A}.meta.json")),
            meta_json(CTX_A, "ctx_a", "d"),
        )
        .unwrap();
        wal::append_batch(
            &writer.join(format!("{CTX_A}.wal.jsonl")),
            1,
            &[associate("a")],
        )
        .unwrap();
        let state = AppState::boot(writer.to_path_buf(), 64 * 1024 * 1024, None).unwrap();
        let mut shipper = Shipper::claim(
            local_store(&bucket),
            StorePath::default(),
            url_of(tag),
            writer.to_path_buf(),
            Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
            state,
            None,
            true,
        )
        .await
        .unwrap();
        shipper.cycle().await.unwrap();
        if retire {
            shipper.retire_generation().await;
        }
        bucket
    }

    /// A reader whose manifest snapshot has aged while the writer kept
    /// shipping — the boot-time race a replica (or stateless boot)
    /// falls into against a live lineage. Every fetched shape is
    /// covered: a published file replaced under the reader (the meta,
    /// via hydrate_shared; the image, via first touch) and a log lane
    /// whose series was reset and its old segments removed. Each
    /// mismatch must arbitrate through a manifest re-read and land the
    /// NEWER bytes, not refuse as rot — a replica booting against an
    /// actively-shipping writer would otherwise crash-loop on a window
    /// it can never win.
    #[tokio::test]
    async fn a_mismatch_against_a_moving_lineage_heals_through_a_manifest_reread() {
        let bucket = scratch("race-bucket");
        let writer = scratch("race-writer");
        std::fs::write(writer.join(format!("{CTX_A}.ctx")), b"image-v1").unwrap();
        std::fs::write(
            writer.join(format!("{CTX_A}.meta.json")),
            meta_json(CTX_A, "ctx_a", "d"),
        )
        .unwrap();
        wal::append_batch(
            &writer.join(format!("{CTX_A}.wal.jsonl")),
            1,
            &[associate("a")],
        )
        .unwrap();
        let state = AppState::boot(writer.clone(), 64 * 1024 * 1024, None).unwrap();
        let mut shipper = Shipper::claim(
            local_store(&bucket),
            StorePath::default(),
            url_of("race"),
            writer.clone(),
            Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
            state,
            None,
            true,
        )
        .await
        .unwrap();
        shipper.cycle().await.unwrap();

        // The reader's snapshot: cycle 1's manifest, held while the
        // writer moves on.
        let store = local_store(&bucket);
        let root = ship::gen_root(&StorePath::default(), 1);
        let stale = ship::read_manifest(store.as_ref(), &root)
            .await
            .unwrap()
            .expect("cycle 1 wrote a manifest");
        let stale_series = stale.lanes[format!("{CTX_A}.wal.jsonl").as_str()].series;

        // Cycle 2: the image and meta are replaced, and the WAL's
        // series resets (the writer's flush truncated it) — every
        // extent the stale snapshot describes is now wrong.
        std::fs::write(writer.join(format!("{CTX_A}.ctx")), b"image-v2-and-longer").unwrap();
        std::fs::write(
            writer.join(format!("{CTX_A}.meta.json")),
            meta_json(CTX_A, "ctx_a", "moved on"),
        )
        .unwrap();
        std::fs::write(writer.join(format!("{CTX_A}.wal.jsonl")), b"").unwrap();
        wal::append_batch(
            &writer.join(format!("{CTX_A}.wal.jsonl")),
            9,
            &[associate("b")],
        )
        .unwrap();
        shipper.cycle().await.unwrap();
        // The old series' segments age out of the bucket (a cleanup a
        // future shipper may run; simulated here) — the stale lane
        // fetch cannot even 404 its way to the old bytes.
        let old_segment_prefix = format!("{stale_series:010}-");
        for entry in walk_files(&bucket) {
            let is_old_segment = entry
                .parent()
                .and_then(|parent| parent.parent())
                .and_then(|lane_dir| lane_dir.file_name())
                .is_some_and(|dir| dir == "wal")
                && entry
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(&old_segment_prefix));
            if is_old_segment {
                std::fs::remove_file(entry).unwrap();
            }
        }

        let target = scratch("race-target");
        let hydrator = Hydrator::new(
            Arc::clone(&store),
            1,
            root,
            target.clone(),
            stale,
            LanePolicy::ShippedExact,
        );
        // The shared pass fetches the meta: bytes v2 vs snapshot v1.
        hydrator
            .hydrate_shared()
            .await
            .expect("a moving lineage heals through the manifest re-read");
        assert_eq!(
            std::fs::read_to_string(target.join(format!("{CTX_A}.meta.json"))).unwrap(),
            meta_json(CTX_A, "ctx_a", "moved on")
        );
        // First touch fetches the image and the lane: both stale.
        hydrator.ensure_context(CTX_A).unwrap();
        assert_eq!(
            std::fs::read(target.join(format!("{CTX_A}.ctx"))).unwrap(),
            b"image-v2-and-longer"
        );
        let lane = std::fs::read(target.join(format!("{CTX_A}.wal.jsonl"))).unwrap();
        assert!(
            String::from_utf8_lossy(&lane).contains("\"b\""),
            "the healed lane carries cycle 2's records"
        );
        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&writer);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// The `ship::fetch` failure itself — not just a bytes/manifest
    /// mismatch after a successful download — must reach
    /// [`Hydrator::refreshed_extent`]'s arbiter for a PUBLISHED file,
    /// exactly like it already does for a log lane
    /// (`fetch_lane_if_stale`). Simulates the transient-NotFound window
    /// `ship::fetch`'s own doc names ("the lineage moved and took this
    /// object with it"): the published object is missing when the
    /// first fetch attempt runs, then reappears — under the SAME
    /// generation, SAME manifest entry — well inside the arbiter's
    /// retry window. Before the fix this `?`-ed straight out of
    /// `fetch_published_if_stale` as a hard `NotFound` error, refusing
    /// `hydrate_shared` (and so a replica's boot) outright instead of
    /// retrying.
    #[tokio::test]
    async fn a_published_files_transient_not_found_heals_through_the_same_arbiter_as_a_lane() {
        let (bucket, writer) = shipped_bucket("published-notfound", false).await;
        let store = local_store(&bucket);
        let root = ship::gen_root(&StorePath::default(), 1);
        let manifest = ship::read_manifest(store.as_ref(), &root)
            .await
            .unwrap()
            .expect("generation 1 shipped a manifest");

        // The published object vanishes out from under the reader —
        // indistinguishable, from here, from a lineage move that
        // dropped it (see `ship::fetch`'s own doc on why it keeps
        // `NotFound` as its own `io::ErrorKind`).
        let object_path = published_path(&bucket, 1, &format!("{CTX_A}.meta.json"));
        assert!(object_path.is_file(), "the shipper published this object");
        let original = std::fs::read(&object_path).unwrap();
        std::fs::remove_file(&object_path).unwrap();

        // Reappears well inside `FETCH_REFRESH_ROUNDS` *
        // `FETCH_REFRESH_PAUSE`'s retry window — the manifest entry
        // itself never changes, matching a lineage move that simply
        // hadn't finished landing yet.
        let restore_path = object_path.clone();
        let restore_bytes = original.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            std::fs::write(&restore_path, &restore_bytes).unwrap();
        });

        let target = scratch("published-notfound-target");
        let hydrator = Hydrator::new(
            Arc::clone(&store),
            1,
            root,
            target.clone(),
            manifest,
            LanePolicy::ShippedExact,
        );
        hydrator
            .hydrate_shared()
            .await
            .expect("a transiently-missing published object heals through the arbiter");
        assert_eq!(
            std::fs::read(target.join(format!("{CTX_A}.meta.json"))).unwrap(),
            original
        );

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&writer);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// The refusal the retry must NOT soften: bytes disagreeing with a
    /// manifest that is not moving is rot, and it still fails the
    /// fetch after the re-read rounds expire.
    #[tokio::test]
    async fn true_rot_still_refuses_after_the_reread_rounds() {
        let (bucket, writer) = shipped_bucket("rot-arbiter", true).await;
        let store = local_store(&bucket);
        let root = ship::gen_root(&StorePath::default(), 1);
        let manifest = ship::read_manifest(store.as_ref(), &root)
            .await
            .unwrap()
            .unwrap();

        // The object rots in place; the manifest never moves.
        let meta = published_path(&bucket, 1, &format!("{CTX_A}.meta.json"));
        std::fs::write(&meta, b"rotten").unwrap();

        let target = scratch("rot-arbiter-target");
        let hydrator = Hydrator::new(
            Arc::clone(&store),
            1,
            root,
            target.clone(),
            manifest,
            LanePolicy::ShippedExact,
        );
        let error = hydrator
            .hydrate_shared()
            .await
            .expect_err("a stable manifest disagreeing with the bytes is rot");
        assert!(
            error.to_string().contains("do not match"),
            "unexpected error: {error}"
        );
        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&writer);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// Delegates every call to `inner` except reads of one specific
    /// key, which always answer a non-`NotFound`, non-`InvalidData`
    /// error (`ship::fetch` collapses everything but a 404 to
    /// `io::ErrorKind::Other`) — a permanent failure shape, counted so
    /// the test below can assert it is tried exactly once rather than
    /// spending `FETCH_REFRESH_ROUNDS` retries on something that will
    /// never heal.
    #[derive(Debug)]
    struct PermanentGetFailStore {
        inner: Arc<dyn ObjectStore>,
        fails_on: StorePath,
        attempts: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl std::fmt::Display for PermanentGetFailStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "PermanentGetFailStore({})", self.inner)
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for PermanentGetFailStore {
        async fn put_opts(
            &self,
            location: &StorePath,
            payload: object_store::PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &StorePath,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &StorePath,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            if *location == self.fails_on {
                self.attempts
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Err(object_store::Error::Generic {
                    store: "permanent-get-fail",
                    source: "injected permanent failure (e.g. a revoked credential)".into(),
                });
            }
            self.inner.get_opts(location, options).await
        }

        fn delete_stream(
            &self,
            locations: futures_util::stream::BoxStream<'static, object_store::Result<StorePath>>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<StorePath>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&StorePath>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&StorePath>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &StorePath,
            to: &StorePath,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    /// Fails every read unconditionally, counted — for a test that
    /// only needs "the underlying transport is dead" and does not care
    /// which specific object was asked for (unlike
    /// [`PermanentGetFailStore`], which targets one path so sibling
    /// files still resolve normally).
    #[derive(Debug)]
    struct AlwaysFailsGetStore {
        inner: Arc<dyn ObjectStore>,
        attempts: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl std::fmt::Display for AlwaysFailsGetStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "AlwaysFailsGetStore({})", self.inner)
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for AlwaysFailsGetStore {
        async fn put_opts(
            &self,
            location: &StorePath,
            payload: object_store::PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &StorePath,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            _location: &StorePath,
            _options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(object_store::Error::Generic {
                store: "always-fails-get",
                source: "injected permanent failure (e.g. a revoked credential)".into(),
            })
        }

        fn delete_stream(
            &self,
            locations: futures_util::stream::BoxStream<'static, object_store::Result<StorePath>>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<StorePath>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&StorePath>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&StorePath>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &StorePath,
            to: &StorePath,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    /// The lane-fetch twin of
    /// `a_permanent_published_fetch_failure_is_not_spent_on_the_reread_arbiter`
    /// (issue #708): `fetch_lane_if_stale`'s own retryable-kind guard
    /// was always correct (the bug #713 fixed was
    /// `fetch_published_if_stale` sending everything through the
    /// arbiter), but nothing exercised a genuinely permanent lane
    /// fetch failure directly — a `with true` mutant on this guard
    /// would still pass every existing test.
    #[tokio::test]
    async fn fetch_lane_if_stale_a_permanent_failure_is_not_spent_on_the_reread_arbiter() {
        let (bucket, _writer) = shipped_bucket("lane-permanent-fail", false).await;
        let inner = local_store(&bucket);
        let root = ship::gen_root(&StorePath::default(), 1);
        let manifest = ship::read_manifest(inner.as_ref(), &root)
            .await
            .unwrap()
            .expect("generation 1 shipped a manifest");
        let lane_name = format!("{CTX_A}.wal.jsonl");
        let lane = *manifest
            .lanes
            .get(&lane_name)
            .expect("the family ships a wal lane");

        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store: Arc<dyn ObjectStore> = Arc::new(AlwaysFailsGetStore {
            inner,
            attempts: Arc::clone(&attempts),
        });
        let target = scratch("lane-permanent-fail-target");
        let hydrator = Hydrator::new(
            store,
            1,
            root.clone(),
            target.clone(),
            manifest,
            LanePolicy::ShippedExact,
        );

        let error = hydrator
            .fetch_lane_if_stale(&root, &lane_name, lane)
            .await
            .expect_err("a permanent failure must surface, not heal");
        assert_eq!(
            error.kind(),
            io::ErrorKind::Other,
            "unexpected error: {error}"
        );
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a non-retryable error kind must not be spent on the reread arbiter's rounds"
        );

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// Counts every `get_opts` call while otherwise behaving exactly
    /// like `inner` — for a test asserting the store was never even
    /// asked, not for injecting failures (unlike
    /// [`PermanentGetFailStore`]/[`AlwaysFailsGetStore`]).
    #[derive(Debug)]
    struct CountingGetStore {
        inner: Arc<dyn ObjectStore>,
        gets: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl std::fmt::Display for CountingGetStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "CountingGetStore({})", self.inner)
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for CountingGetStore {
        async fn put_opts(
            &self,
            location: &StorePath,
            payload: object_store::PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &StorePath,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &StorePath,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.get_opts(location, options).await
        }

        fn delete_stream(
            &self,
            locations: futures_util::stream::BoxStream<'static, object_store::Result<StorePath>>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<StorePath>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&StorePath>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&StorePath>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &StorePath,
            to: &StorePath,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    /// `fetch_lane_if_stale`'s LOCAL read (unlike the remote fetch
    /// below it) folds `NotFound` into "nothing local yet, go fetch" —
    /// a `with true` mutant on that guard would fold EVERY local read
    /// error the same way, silently treating "this path is not even a
    /// regular file" as "not found" and proceeding to fetch. The
    /// bucket genuinely holds this lane, so a bare `error.kind() !=
    /// NotFound` check cannot tell the two paths apart (both end in a
    /// non-`NotFound` error — the correct code's propagated read
    /// error, or the mutant's later failure writing a real file over
    /// the still-standing directory): whether the store was ever
    /// asked is the one signal that does not coincide.
    #[tokio::test]
    async fn fetch_lane_if_stale_propagates_a_real_local_read_error_not_just_not_found() {
        let (bucket, _writer) = shipped_bucket("lane-not-a-file", true).await;
        let inner = local_store(&bucket);
        let root = ship::gen_root(&StorePath::default(), 1);
        let manifest = ship::read_manifest(inner.as_ref(), &root)
            .await
            .unwrap()
            .expect("generation 1 shipped a manifest");
        let lane_name = format!("{CTX_A}.wal.jsonl");
        let lane = *manifest
            .lanes
            .get(&lane_name)
            .expect("the family ships a wal lane");

        let gets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store: Arc<dyn ObjectStore> = Arc::new(CountingGetStore {
            inner,
            gets: Arc::clone(&gets),
        });
        let target = scratch("lane-not-a-file-target");
        std::fs::create_dir(target.join(&lane_name)).unwrap();
        let hydrator = Hydrator::new(
            store,
            1,
            root.clone(),
            target.clone(),
            manifest,
            LanePolicy::ShippedExact,
        );
        let error = hydrator
            .fetch_lane_if_stale(&root, &lane_name, lane)
            .await
            .expect_err("a directory in place of the lane file is not NotFound");
        assert_ne!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert_eq!(
            gets.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a real local read error must refuse before ever asking the store"
        );

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// A permanent fetch failure (a permission error, a collapsed
    /// transport failure — anything that is not the lineage moving)
    /// must not be handed to [`Hydrator::refreshed_extent`]: that
    /// arbiter's whole premise is "maybe the writer just shipped a
    /// newer generation", which spending `FETCH_REFRESH_ROUNDS` re-
    /// reads (~600ms) cannot help with something that will never
    /// heal. Before the fix, `fetch_published_if_stale` sent every
    /// error through the arbiter regardless of kind — this asserts
    /// the published-file fetcher now selects the SAME retryable
    /// kinds `fetch_lane_if_stale` always has (`InvalidData` /
    /// `NotFound`), so a permanent failure fails on the first
    /// attempt.
    #[tokio::test]
    async fn a_permanent_published_fetch_failure_is_not_spent_on_the_reread_arbiter() {
        let (bucket, writer) = shipped_bucket("published-permanent-fail", false).await;
        let inner = local_store(&bucket);
        let root = ship::gen_root(&StorePath::default(), 1);
        let manifest = ship::read_manifest(inner.as_ref(), &root)
            .await
            .unwrap()
            .expect("generation 1 shipped a manifest");

        let fails_on = published_key(&bucket, 1, &format!("{CTX_A}.meta.json"));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store: Arc<dyn ObjectStore> = Arc::new(PermanentGetFailStore {
            inner,
            fails_on,
            attempts: Arc::clone(&attempts),
        });

        let target = scratch("published-permanent-fail-target");
        let hydrator = Hydrator::new(
            Arc::clone(&store),
            1,
            root,
            target.clone(),
            manifest,
            LanePolicy::ShippedExact,
        );
        let error = hydrator
            .hydrate_shared()
            .await
            .expect_err("a permanent failure must surface, not heal");
        assert_eq!(
            error.kind(),
            io::ErrorKind::Other,
            "unexpected error: {error}"
        );
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a non-retryable error kind must not be spent on the reread arbiter's rounds"
        );

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&writer);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// Every file under `dir`, recursively — the tests' tiny walker.
    fn walk_files(dir: &FsPath) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(current) = stack.pop() {
            for entry in std::fs::read_dir(current).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        files
    }

    fn url_of(tag: &str) -> String {
        format!("file://taguru-test-{tag}")
    }

    #[tokio::test]
    async fn a_generation_shipped_before_1277_still_hydrates() {
        let (bucket, writer) = shipped_bucket("pre-1277", true).await;
        rewrite_as_a_pre_1277_generation(&bucket, 1);
        let target = scratch("pre-1277-target");
        let hydrator = prepared(&bucket, &target, "pre-1277").await.unwrap();
        hydrator.ensure_context(CTX_A).unwrap();
        for name in ["ctx", "meta.json", "wal.jsonl"].map(|kind| format!("{CTX_A}.{kind}")) {
            assert_eq!(
                std::fs::read(target.join(&name)).unwrap(),
                std::fs::read(writer.join(&name)).unwrap(),
                "{name}"
            );
        }
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_empty_directory_hydrates_shared_files_then_families_on_demand() {
        let (bucket, _writer) = shipped_bucket("lazy", true).await;
        let target = scratch("lazy-target");
        let store = local_store(&bucket);

        let hydrator = prepare(
            &store,
            &StorePath::default(),
            &url_of("lazy"),
            &target,
            false,
        )
        .await
        .unwrap()
        .expect("an empty directory against a complete generation hydrates");

        // Shared pass: the sidecar meta landed (enumeration needs it);
        // the image and the log did not (they are the lazy payload).
        assert!(target.join(format!("{CTX_A}.meta.json")).exists());
        assert!(!target.join(format!("{CTX_A}.ctx")).exists());
        assert!(!target.join(format!("{CTX_A}.wal.jsonl")).exists());
        assert_eq!(hydrator.context_stems(), [CTX_A.to_string()]);
        assert!(!hydrator.drained());

        // The directory is durably marked as a cache of generation 1,
        // before any claim exists.
        let record = ship::read_replication_record(&target)
            .unwrap()
            .expect("cache mode is recorded");
        assert_eq!(record.hydrated_from, Some(1));
        assert_eq!(record.claimed_generation, None);

        // First touch materializes the family, verified; a second
        // touch (and an unknown stem) is a no-op.
        hydrator.ensure_context(CTX_A).unwrap();
        assert_eq!(
            std::fs::read(target.join(format!("{CTX_A}.ctx"))).unwrap(),
            b"image-v1"
        );
        assert!(target.join(format!("{CTX_A}.wal.jsonl")).exists());
        assert!(hydrator.drained());
        hydrator.ensure_context(CTX_A).unwrap();
        hydrator.ensure_context("never-shipped").unwrap();

        // A vetoed family stays vetoed (drained, but never refetched),
        // and boot no longer enumerates it as a context.
        hydrator.veto(CTX_A).unwrap();
        assert!(hydrator.drained());
        assert!(hydrator.context_stems().is_empty());
        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// `spawn_background_fill` has exactly one caller in the whole
    /// crate — `main.rs`'s serve path — and nothing in this suite
    /// exercised it before: every other test drives the pending state
    /// straight through `ensure_context`. Deleting the whole function
    /// body would leave every OTHER test green.
    #[tokio::test]
    async fn spawn_background_fill_drains_a_pending_family_on_its_own() {
        let (bucket, _writer) = shipped_bucket("bgfill", true).await;
        let target = scratch("bgfill-target");
        let store = local_store(&bucket);

        let hydrator = prepare(
            &store,
            &StorePath::default(),
            &url_of("bgfill"),
            &target,
            false,
        )
        .await
        .unwrap()
        .expect("an empty directory against a complete generation hydrates");
        assert!(!hydrator.drained());

        hydrator.spawn_background_fill(|| (), |_| Ok(()));
        for _ in 0..150 {
            if hydrator.drained() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            hydrator.drained(),
            "the background fill thread must land the pending family on its own"
        );
        assert_eq!(
            std::fs::read(target.join(format!("{CTX_A}.ctx"))).unwrap(),
            b"image-v1"
        );

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// `failed |= hydrator.ensure_context(&stem).is_err()` picks the
    /// fill thread's 30s-vs-200ms retry cadence — a `|=`->`&=` mutant
    /// makes `failed` permanently stuck at `false` (its initial
    /// value), so a family that can never heal gets hammered every
    /// 200ms forever instead of backing off. Counting attempts over a
    /// window well under 30s but well over a few 200ms ticks tells the
    /// two cadences apart without needing to observe the sleep itself.
    /// Several pending families land in one fill pass, fetched in
    /// parallel (the same `parallel_map` shape the boot preload uses):
    /// every family's image is local and the hydrator drains, whatever
    /// order the workers finished in.
    #[tokio::test]
    async fn spawn_background_fill_lands_several_pending_families_in_parallel() {
        let bucket = scratch("bgfill-many-bucket");
        let writer = scratch("bgfill-many-writer");
        for stem in [CTX_A, CTX_B, CTX_C, CTX_D] {
            std::fs::write(writer.join(format!("{stem}.ctx")), format!("image-{stem}")).unwrap();
            std::fs::write(
                writer.join(format!("{stem}.meta.json")),
                meta_json(stem, stem, "d"),
            )
            .unwrap();
            wal::append_batch(
                &writer.join(format!("{stem}.wal.jsonl")),
                1,
                &[associate("a")],
            )
            .unwrap();
        }
        let state = AppState::boot(writer.clone(), 64 * 1024 * 1024, None).unwrap();
        let mut shipper = Shipper::claim(
            local_store(&bucket),
            StorePath::default(),
            url_of("bgfill-many"),
            writer.clone(),
            Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
            state,
            None,
            true,
        )
        .await
        .unwrap();
        shipper.cycle().await.unwrap();
        shipper.retire_generation().await;

        let target = scratch("bgfill-many-target");
        let store = local_store(&bucket);
        let hydrator = prepare(
            &store,
            &StorePath::default(),
            &url_of("bgfill-many"),
            &target,
            false,
        )
        .await
        .unwrap()
        .expect("an empty directory against a complete generation hydrates");
        assert!(!hydrator.drained());

        hydrator.spawn_background_fill(|| (), |_| Ok(()));
        for _ in 0..300 {
            if hydrator.drained() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(hydrator.drained(), "every pending family must land");
        for stem in [CTX_A, CTX_B, CTX_C, CTX_D] {
            assert_eq!(
                std::fs::read(target.join(format!("{stem}.ctx"))).unwrap(),
                format!("image-{stem}").as_bytes(),
                "{stem}"
            );
            assert!(target.join(format!("{stem}.wal.jsonl")).exists(), "{stem}");
        }

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&writer);
        let _ = std::fs::remove_dir_all(&target);
    }

    #[tokio::test]
    async fn spawn_background_fill_backs_off_after_a_failed_attempt_not_every_200ms() {
        let (bucket, writer) = shipped_bucket("bgfill-fail", false).await;
        let inner_store = local_store(&bucket);
        let root = ship::gen_root(&StorePath::default(), 1);
        let manifest = ship::read_manifest(inner_store.as_ref(), &root)
            .await
            .unwrap()
            .expect("generation 1 shipped a manifest");

        let fails_on = published_key(&bucket, 1, &format!("{CTX_A}.ctx"));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store: Arc<dyn ObjectStore> = Arc::new(PermanentGetFailStore {
            inner: inner_store,
            fails_on,
            attempts: Arc::clone(&attempts),
        });

        let target = scratch("bgfill-fail-target");
        let hydrator = Arc::new(Hydrator::new(
            store,
            1,
            root,
            target.clone(),
            manifest,
            LanePolicy::ShippedExact,
        ));
        hydrator.spawn_background_fill(|| (), |_| Ok(()));
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        let seen = attempts.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            seen <= 2,
            "a family that never heals must back off to a slow retry, not spin every \
             200ms: {seen} attempts in 1.5s"
        );
        assert!(!hydrator.drained());

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&writer);
        let _ = std::fs::remove_dir_all(&target);
    }

    #[test]
    fn essentially_empty_accepts_only_the_bookkeeping_files() {
        // A `&&`->`||` mutation is invisible on a directory with a
        // real file (either operand alone already forces `false`) —
        // it only shows up on a directory that holds NOTHING but one
        // of the two bookkeeping names, where the correct code must
        // still call the directory empty.
        let dir = scratch("essentially-empty-lock-only");
        std::fs::write(dir.join(".taguru.lock"), b"").unwrap();
        assert!(essentially_empty(&dir).unwrap());

        std::fs::write(dir.join("ctx_a.ctx"), b"real data").unwrap();
        assert!(!essentially_empty(&dir).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_directory_named_like_a_staging_file_is_not_empty() {
        let dir = scratch("essentially-empty-staging-directory");
        std::fs::create_dir(dir.join("backup.tmp1-1")).unwrap();
        assert!(!essentially_empty(&dir).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_volume_with_anything_beside_an_empty_lost_and_found_is_not_empty() {
        let dir = scratch("essentially-empty-lost-and-found");
        let lost_and_found = dir.join("lost+found");
        std::fs::create_dir(&lost_and_found).unwrap();
        assert!(essentially_empty(&dir).unwrap());

        for data in ["ctx_a.ctx", "lost+found/#12", "lost+found/#13/ctx_a.ctx"] {
            let file = dir.join(data);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, b"real data").unwrap();
            assert!(!essentially_empty(&dir).unwrap(), "{data}");
            std::fs::remove_file(&file).unwrap();
        }
        std::fs::remove_dir_all(&lost_and_found).unwrap();

        std::fs::write(&lost_and_found, b"a file, not the directory").unwrap();
        assert!(!essentially_empty(&dir).unwrap());
        std::fs::remove_file(&lost_and_found).unwrap();

        std::fs::create_dir(dir.join("archive")).unwrap();
        assert!(!essentially_empty(&dir).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fresh_ext4_volume_hydrates_for_a_writer_and_a_replica() {
        use std::os::unix::fs::PermissionsExt;
        let tag = "fresh-ext4-volume";
        let (bucket, _writer) = shipped_bucket(tag, true).await;
        for (replica, mode) in [(false, 0o700), (false, 0o000), (true, 0o700), (true, 0o000)] {
            let target = scratch(&format!("{tag}-{replica}-{mode}"));
            let lost_and_found = target.join("lost+found");
            std::fs::create_dir(&lost_and_found).unwrap();
            let set_mode = |mode| {
                let permissions = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(&lost_and_found, permissions).unwrap();
            };
            set_mode(mode);

            let hydrator = if replica {
                let store = local_store(&bucket);
                prepare_replica(&store, &StorePath::default(), &url_of(tag), &target)
                    .await
                    .unwrap()
            } else {
                prepared(&bucket, &target, tag)
                    .await
                    .expect("the volume holds nothing of its own")
            };

            assert_eq!(
                hydrator.context_stems(),
                [CTX_A],
                "replica: {replica}, mode: {mode:o}"
            );
            set_mode(0o700);
            let _ = std::fs::remove_dir_all(target);
        }
        let _ = std::fs::remove_dir_all(bucket);
    }

    #[tokio::test]
    async fn files_a_repair_put_into_lost_and_found_are_data_for_a_writer_and_a_replica() {
        let tag = "repaired-ext4-volume";
        let (bucket, _writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        let recovered = target.join("lost+found/#12");
        std::fs::create_dir(target.join("lost+found")).unwrap();
        std::fs::write(&recovered, b"recovered").unwrap();

        let store = local_store(&bucket);
        let refused = prepare_replica(&store, &StorePath::default(), &url_of(tag), &target).await;
        let error = refused.expect_err("the replica must be refused");
        assert!(error.to_string().contains("holds data"), "{error}");
        assert!(prepared(&bucket, &target, tag).await.is_none());
        assert_eq!(std::fs::read(&recovered).unwrap(), b"recovered");
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_start_cut_off_before_its_first_record_still_hydrates() {
        let tag = "staged-first-record";
        let (bucket, _writer) = shipped_bucket(tag, true).await;
        for replica in [false, true] {
            let target = scratch(&format!("{tag}-{replica}"));
            std::fs::write(target.join(".taguru.tmp1-1"), b"").unwrap();

            let hydrator = if replica {
                let store = local_store(&bucket);
                prepare_replica(&store, &StorePath::default(), &url_of(tag), &target)
                    .await
                    .unwrap()
            } else {
                prepared(&bucket, &target, tag)
                    .await
                    .expect("the directory holds nothing of its own")
            };

            assert_eq!(hydrator.context_stems(), [CTX_A], "replica: {replica}");
            let _ = std::fs::remove_dir_all(target);
        }
        let _ = std::fs::remove_dir_all(bucket);
    }

    fn occupy_the_next_staging_names(dir: &FsPath) {
        let record = dir.join(ship::REPLICATION_RECORD);
        let staged = crate::storage::stage_bytes(&record, b"", false).unwrap();
        let name = staged.to_str().unwrap();
        let (process, nonce) = name.rsplit_once('-').unwrap();
        let next: u64 = nonce.parse::<u64>().unwrap() + 1;
        for nonce in next..next + 100 {
            std::fs::write(format!("{process}-{nonce}"), b"").unwrap();
        }
    }

    #[tokio::test]
    async fn starts_cut_off_again_and_again_do_not_use_up_the_staging_names() {
        let tag = "staged-names-used-up";
        let (shipped, _writer) = shipped_bucket(tag, true).await;
        let virgin = scratch(&format!("{tag}-virgin"));
        for (bucket, contexts) in [(&shipped, vec![CTX_A.to_string()]), (&virgin, vec![])] {
            let store = local_store(bucket);

            let writer = scratch(&format!("{tag}-writer"));
            occupy_the_next_staging_names(&writer);
            let (hydrator, claimed) = claimed_at_boot(&store, &writer, tag, false).await.unwrap();
            let hydrated = hydrator.map(|hydrator| hydrator.context_stems());
            assert_eq!(hydrated.unwrap_or_default(), contexts);
            assert!(claimed.is_some());

            let replica = scratch(&format!("{tag}-replica"));
            occupy_the_next_staging_names(&replica);
            let (hydrator, _lock) = replica_at_boot(&store, &replica, tag).await.unwrap();
            assert_eq!(hydrator.context_stems(), contexts);
            for dir in [writer, replica] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
        for dir in [shipped, virgin] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_replica_start_leaves_the_staging_files_of_a_running_server() {
        let tag = "staged-by-a-running-server";
        let virgin = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        let staged = target.join(".taguru.tmp1-1");
        std::fs::write(&staged, b"").unwrap();
        let store = local_store(&virgin);

        let running = crate::storage::lock_data_dir(&target).unwrap();
        replica_at_boot(&store, &target, tag).await.unwrap_err();
        assert!(staged.exists());

        drop(running);
        replica_at_boot(&store, &target, tag).await.unwrap();
        assert!(!staged.exists());
        for dir in [virgin, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_missing_directory_is_essentially_empty() {
        let parent = scratch("essentially-empty-missing-parent");
        assert!(essentially_empty(&parent.join("missing")).unwrap());
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn essentially_empty_propagates_a_real_io_error_not_just_not_found() {
        // The `NotFound` guard's `with true` mutant folds EVERY
        // `read_dir` error into "empty" — a path that exists but is
        // not a directory produces a non-`NotFound` error the correct
        // code must propagate instead.
        let path = scratch("essentially-empty-not-a-dir-parent").join("not-a-dir");
        std::fs::write(&path, b"a plain file, not a directory").unwrap();
        let error = essentially_empty(&path).expect_err("a file is not a directory");
        assert_ne!(error.kind(), io::ErrorKind::NotFound, "{error}");
    }

    #[tokio::test]
    async fn hydrate_shared_reports_fetched_then_reused_then_removed() {
        let (bucket, _writer) = shipped_bucket("shared-counters", true).await;
        let store = local_store(&bucket);
        let root = ship::gen_root(&StorePath::default(), 1);
        let manifest = ship::read_manifest(store.as_ref(), &root)
            .await
            .unwrap()
            .expect("generation 1 shipped a manifest");
        let target = scratch("shared-counters-target");
        let hydrator = Hydrator::new(
            Arc::clone(&store),
            1,
            root.clone(),
            target.clone(),
            manifest.clone(),
            LanePolicy::ShippedExact,
        );

        let first = hydrator.hydrate_shared().await.unwrap();
        assert_eq!((first.fetched, first.reused, first.removed), (1, 0, 0));

        let second = hydrator.hydrate_shared().await.unwrap();
        assert_eq!((second.fetched, second.reused, second.removed), (0, 1, 0));

        std::fs::write(target.join("orphan.txt"), b"a relic").unwrap();
        let third = hydrator.hydrate_shared().await.unwrap();
        assert_eq!((third.fetched, third.reused, third.removed), (0, 1, 1));
        assert!(!target.join("orphan.txt").exists());

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// The non-UTF-8-filename removal arm is a SEPARATE `report.removed
    /// += 1` site from the "manifest does not carry this name" one
    /// `hydrate_shared_reports_fetched_then_reused_then_removed`
    /// already covers — a name that cannot even be read as a manifest
    /// key (those are JSON strings) can only be a relic. Skips itself
    /// on a filesystem that refuses to create the fixture (APFS/HFS+
    /// enforce valid UTF-8 filenames; ext4 does not) — CI's
    /// Linux runners still exercise it.
    #[tokio::test]
    async fn hydrate_shared_counts_a_non_utf8_relic_as_removed() {
        use std::os::unix::ffi::OsStrExt;
        let target = scratch("shared-non-utf8-target");
        let bogus_name = std::ffi::OsStr::from_bytes(b"bogus-\xff-name");
        if std::fs::write(target.join(bogus_name), b"x").is_err() {
            eprintln!(
                "skipping: this filesystem refuses a non-UTF-8 filename \
                 (expected on APFS/HFS+)"
            );
            let _ = std::fs::remove_dir_all(&target);
            return;
        }

        let (bucket, _writer) = shipped_bucket("shared-non-utf8", true).await;
        let store = local_store(&bucket);
        let root = ship::gen_root(&StorePath::default(), 1);
        let manifest = ship::read_manifest(store.as_ref(), &root)
            .await
            .unwrap()
            .expect("generation 1 shipped a manifest");
        let hydrator = Hydrator::new(
            store,
            1,
            root.clone(),
            target.clone(),
            manifest,
            LanePolicy::ShippedExact,
        );

        let report = hydrator.hydrate_shared().await.unwrap();
        assert_eq!(report.removed, 1);
        assert!(!target.join(bogus_name).exists());

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&target);
    }

    #[tokio::test]
    async fn hydrate_family_reports_fetched_then_reused() {
        let (bucket, _writer) = shipped_bucket("family-counters", true).await;
        let store = local_store(&bucket);
        let root = ship::gen_root(&StorePath::default(), 1);
        let manifest = ship::read_manifest(store.as_ref(), &root)
            .await
            .unwrap()
            .expect("generation 1 shipped a manifest");
        let sig = FamilySig::of(&manifest, CTX_A);
        let target = scratch("family-counters-target");
        let hydrator = Hydrator::new(
            store,
            1,
            root.clone(),
            target.clone(),
            manifest,
            LanePolicy::ShippedExact,
        );

        let (fetched, reused) = hydrator.hydrate_family(CTX_A, &root, &sig).await.unwrap();
        assert_eq!((fetched, reused), (2, 0), "image + wal lane");

        let (fetched, reused) = hydrator.hydrate_family(CTX_A, &root, &sig).await.unwrap();
        assert_eq!((fetched, reused), (0, 2), "every file already matches");

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&target);
    }

    fn image_of(object: &str) -> Vec<u8> {
        let mut context = taguru::context::Context::default();
        context.associate("s", "l", object, 1.0).unwrap();
        context.to_bytes()
    }

    fn publish_image(bucket: &FsPath, image: &[u8], digested: bool) {
        let name = format!("{CTX_A}.ctx");
        let generation = bucket.join(format!("gen-{:020}", 1));
        std::fs::write(published_path(bucket, 1, &name), image).unwrap();
        let complete = generation.join("complete");
        let mut manifest: Manifest =
            serde_json::from_slice(&std::fs::read(&complete).unwrap()).unwrap();
        let extent = manifest.files.get_mut(&name).unwrap();
        *extent = ManifestFile {
            upload: extent.upload,
            ..ManifestFile::of(image)
        };
        if !digested {
            extent.sha256 = None;
        }
        std::fs::write(&complete, serde_json::to_vec(&manifest).unwrap()).unwrap();
    }

    async fn family_hydrator(bucket: &FsPath, target: &FsPath) -> (Hydrator, StorePath, FamilySig) {
        let store = local_store(bucket);
        let root = ship::gen_root(&StorePath::default(), 1);
        let manifest = ship::read_manifest(store.as_ref(), &root)
            .await
            .unwrap()
            .expect("generation 1 has a manifest");
        let sig = FamilySig::of(&manifest, CTX_A);
        let hydrator = Hydrator::new(
            store,
            1,
            root.clone(),
            target.to_path_buf(),
            manifest,
            LanePolicy::ShippedExact,
        );
        (hydrator, root, sig)
    }

    #[tokio::test]
    async fn a_local_image_of_equal_length_but_other_content_is_replaced() {
        let (ours, theirs) = (image_of("red"), image_of("tan"));
        assert_eq!(ours.len(), theirs.len());
        assert_ne!(ours, theirs);
        for digested in [true, false] {
            let tag = format!("equal-length-{digested}");
            let (bucket, _writer) = shipped_bucket(&tag, true).await;
            let target = scratch(&format!("{tag}-target"));
            let local = target.join(format!("{CTX_A}.ctx"));
            std::fs::write(&local, &ours).unwrap();
            publish_image(&bucket, &theirs, digested);

            let (hydrator, root, sig) = family_hydrator(&bucket, &target).await;
            hydrator.hydrate_family(CTX_A, &root, &sig).await.unwrap();
            assert_eq!(
                std::fs::read(&local).unwrap(),
                theirs,
                "digested: {digested}"
            );

            publish_image(&bucket, &ours, digested);
            let (_, _, sig) = family_hydrator(&bucket, &target).await;
            hydrator.hydrate_family(CTX_A, &root, &sig).await.unwrap();
            assert_eq!(
                std::fs::read(&local).unwrap(),
                ours,
                "digested: {digested}, after an earlier check of the same file"
            );
            for dir in [bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn an_unchanged_image_without_a_digest_is_downloaded_once() {
        let (bucket, _writer) = shipped_bucket("undigested-once", true).await;
        let target = scratch("undigested-once-target");
        publish_image(&bucket, &image_of("red"), false);
        let (hydrator, root, sig) = family_hydrator(&bucket, &target).await;

        let first = hydrator.hydrate_family(CTX_A, &root, &sig).await.unwrap();
        let second = hydrator.hydrate_family(CTX_A, &root, &sig).await.unwrap();

        assert_eq!((first, second), ((2, 0), (0, 2)));
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_new_generation_rechecks_only_the_families_its_manifest_cannot_identify() {
        for (digested, new_generation, rechecked) in [
            (true, true, false),
            (false, true, true),
            (false, false, false),
        ] {
            let tag = format!("retarget-{digested}-{new_generation}");
            let (bucket, _writer) = shipped_bucket(&tag, true).await;
            let target = scratch(&format!("{tag}-target"));
            publish_image(&bucket, &image_of("red"), digested);
            let (hydrator, root, _) = family_hydrator(&bucket, &target).await;
            hydrator.ensure_context(CTX_A).unwrap();
            let manifest = ship::read_manifest(hydrator.store.as_ref(), &root)
                .await
                .unwrap()
                .unwrap();

            let generation = if new_generation { 2 } else { 1 };
            let report = hydrator.retarget(generation, root, manifest);

            assert_eq!(
                report.stale.contains(&CTX_A.to_string()),
                rechecked,
                "{tag}"
            );
            for dir in [bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn an_image_the_manifest_digest_confirms_is_reused_without_a_download() {
        let (bucket, _writer) = shipped_bucket("digest-reuse", true).await;
        let target = scratch("digest-reuse-target");
        let image = image_of("red");
        publish_image(&bucket, &image, true);
        std::fs::write(target.join(format!("{CTX_A}.ctx")), &image).unwrap();

        let (hydrator, root, sig) = family_hydrator(&bucket, &target).await;
        let counts = hydrator.hydrate_family(CTX_A, &root, &sig).await.unwrap();

        assert_eq!(counts, (1, 1), "only the wal lane is fetched");
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_hydrating_marker_from_before_the_digest_still_recognises_its_sidecar() {
        let dir = scratch("marker-without-digest");
        let sidecar = meta_json(CTX_A, "ctx_a", "8XdecA");
        std::fs::write(meta_path(&dir, CTX_A), &sidecar).unwrap();
        let landed = ManifestFile {
            sha256: None,
            ..ManifestFile::of(sidecar.as_bytes())
        };
        assert!(
            !landed.identifies_content(),
            "the fixture's CRC is the ambiguous one"
        );
        let marker = hydrating_marker_path(&dir, CTX_A);
        std::fs::write(&marker, serde_json::to_vec(&Some(landed)).unwrap()).unwrap();
        assert!(sidecar_is_as_landed(&dir, CTX_A));

        std::fs::write(meta_path(&dir, CTX_A), meta_json(CTX_A, "wine", "d")).unwrap();
        assert!(!sidecar_is_as_landed(&dir, CTX_A));

        std::fs::remove_file(meta_path(&dir, CTX_A)).unwrap();
        assert!(!sidecar_is_as_landed(&dir, CTX_A));
        std::fs::write(&marker, b"null").unwrap();
        assert!(sidecar_is_as_landed(&dir, CTX_A));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn prepare_continues_on_local_truth_when_a_non_cache_directory_cannot_reach_the_bucket() {
        // The `!empty && !cache_mode` guard (issue #708): a directory
        // with real data and NO replication record — the pre-#128
        // posture — must boot on local truth when the bucket cannot be
        // reached, not refuse. The sibling case (cache_mode OR empty)
        // DOES refuse and is already covered by
        // an_unreachable_bucket_refuses_only_directories_that_cache_it.
        let target = scratch("prepare-local-truth-unreachable");
        std::fs::write(target.join("ctx_a.ctx"), b"pre-existing local data").unwrap();

        let (unreachable, gone) = unreachable_store("prepare-local-truth-unreachable-bucket");

        let hydrator = prepare(
            &unreachable,
            &StorePath::default(),
            &url_of("prepare-local-truth-unreachable"),
            &target,
            false,
        )
        .await
        .expect("an unreachable bucket must not block booting on local truth here");
        assert!(
            hydrator.is_none(),
            "no cache posture is established when local truth wins"
        );

        let _ = std::fs::remove_file(&gone);
        let _ = std::fs::remove_dir_all(&target);
    }

    #[tokio::test]
    async fn prepare_starts_fresh_when_the_bucket_has_a_claim_but_no_complete_generation() {
        let bucket = scratch("no-complete-yet-bucket-prepare");
        let writer = scratch("no-complete-yet-writer-prepare");
        let writer_state = AppState::boot(writer.clone(), 64 * 1024 * 1024, None).unwrap();
        let url = url_of("no-complete-yet-prepare");
        // A claim writes the fence eagerly, before any cycle — no
        // `cycle()` call here, so nothing ever completes a baseline,
        // which is exactly what drives `newest_complete_generation`
        // into its NotFound arm.
        let _shipper = Shipper::claim(
            local_store(&bucket),
            StorePath::default(),
            url.clone(),
            writer.clone(),
            Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
            writer_state,
            None,
            true,
        )
        .await
        .unwrap();

        let store = local_store(&bucket);
        let target = scratch("no-complete-yet-target-prepare");
        let hydrator = prepare(&store, &StorePath::default(), &url, &target, true)
            .await
            .expect("a claim with no complete generation must not be an error");
        assert!(
            hydrator.is_none(),
            "nothing to hydrate from yet; start fresh from local disk"
        );

        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// The sibling of `prepare_starts_fresh_when_the_bucket_has_a_claim_but_no_complete_generation`:
    /// a genuine, non-`NotFound` failure while CHECKING for a complete
    /// generation (the fence lookup itself succeeds) must propagate,
    /// not masquerade as "nothing shipped yet". `take_over: true`
    /// skips the liveness check, which also calls the store — the only
    /// store call between a successful fence lookup and
    /// `newest_complete_generation` must be this one.
    #[tokio::test]
    async fn prepare_propagates_a_real_generation_check_failure_not_just_not_found() {
        let (bucket, _writer) = shipped_bucket("generation-check-fail", true).await;
        let inner = local_store(&bucket);
        let store: Arc<dyn ObjectStore> = Arc::new(AlwaysFailsGetStore {
            inner,
            attempts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        });
        let url = url_of("generation-check-fail");
        let target = scratch("generation-check-fail-target");

        let error = prepare(&store, &StorePath::default(), &url, &target, true)
            .await
            .expect_err("a real head() failure must propagate, not masquerade as nothing shipped");
        assert_ne!(error.kind(), io::ErrorKind::NotFound, "{error}");

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// The `prepare_replica` twin of the test above.
    #[tokio::test]
    async fn prepare_replica_propagates_a_real_generation_check_failure_not_just_not_found() {
        let (bucket, _writer) = shipped_bucket("replica-generation-check-fail", true).await;
        let inner = local_store(&bucket);
        let store: Arc<dyn ObjectStore> = Arc::new(AlwaysFailsGetStore {
            inner,
            attempts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        });
        let url = url_of("replica-generation-check-fail");
        let target = scratch("replica-generation-check-fail-target");

        let error = prepare_replica(&store, &StorePath::default(), &url, &target)
            .await
            .expect_err("a real head() failure must propagate, not masquerade as nothing shipped");
        assert_ne!(error.kind(), io::ErrorKind::NotFound, "{error}");

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&target);
    }

    /// Regression for issue #561's item 10: boot's own `.deleted`
    /// resume sweep must veto the hydrator before its unlink loop runs,
    /// exactly like `AppState::delete` already does live. Without it, a
    /// later `ensure_context` (the background fill, or any first touch
    /// racing right behind boot) would re-fetch the family the deletion
    /// just tore down, resurrecting it on disk.
    #[tokio::test]
    async fn an_unfinished_deletion_resume_vetoes_the_hydrator() {
        let (bucket, writer) = shipped_bucket("delete-resume-veto", true).await;
        let store = local_store(&bucket);
        let root = ship::gen_root(&StorePath::default(), 1);
        let manifest = ship::read_manifest(store.as_ref(), &root)
            .await
            .unwrap()
            .unwrap();

        let target = scratch("delete-resume-veto-target");
        std::fs::write(target.join(format!("{CTX_A}.deleted")), b"").unwrap();

        let hydrator = Arc::new(Hydrator::new(
            Arc::clone(&store),
            1,
            root,
            target.clone(),
            manifest,
            LanePolicy::KeepAckedTail,
        ));

        let _state = AppState::boot_with(
            target.clone(),
            64 * 1024 * 1024,
            None,
            crate::registry::BootOptions {
                hydrator: Some(Arc::clone(&hydrator)),
                ..crate::registry::BootOptions::default()
            },
        )
        .unwrap();

        assert!(!target.join(format!("{CTX_A}.deleted")).exists());
        hydrator.ensure_context(CTX_A).unwrap();
        assert!(
            !target.join(format!("{CTX_A}.ctx")).exists(),
            "a boot-resumed deletion must veto the hydrator, or a later \
             ensure_context (the background fill, or any first touch) \
             re-fetches the family the deletion just tore down"
        );

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&writer);
        let _ = std::fs::remove_dir_all(&target);
    }

    type Passages = std::collections::BTreeMap<String, crate::passages::PassageSubmission>;

    fn one_passage(text: &str) -> Passages {
        std::collections::BTreeMap::from([(
            "a.md".to_string(),
            crate::passages::PassageSubmission {
                text: text.to_string(),
                questions: Vec::new(),
                sections: Vec::new(),
                locators: Vec::new(),
                meta: crate::passages::SourceMeta::default(),
            },
        )])
    }

    fn associate_one(
        state: &AppState,
        object: &str,
    ) -> Result<Result<usize, crate::registry::PartialWrite>, crate::registry::AccessError> {
        let op = crate::registry::AssocOp {
            subject: "蔵".to_string(),
            label: "銘柄".to_string(),
            object: object.to_string(),
            weight: 1.0,
            source: None,
            paragraph: None,
        };
        state.add_associations(CTX_A, vec![op], taguru::deadline::Deadline::unbounded())
    }

    /// Every byte `dir` holds of the context's family.
    fn family_bytes(dir: &FsPath) -> u64 {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|file| file.unwrap())
            .filter(|file| file.file_name().to_string_lossy().starts_with(CTX_A))
            .map(|file| file.metadata().unwrap().len())
            .sum()
    }

    /// A retired bucket holding one real context — an image, and bytes
    /// in both log lanes — and the smallest size the family has
    /// while a storage-quota gate empties the logs one after the other.
    async fn real_family_bucket(tag: &str) -> (PathBuf, u64) {
        let bucket = scratch(&format!("{tag}-bucket"));
        let writer = scratch(&format!("{tag}-writer"));
        let state = AppState::boot(writer.clone(), 64 * 1024 * 1024, None).unwrap();
        assert!(matches!(
            state.create_if_absent(CTX_A, "sake", crate::registry::ContextMeta::default()),
            Ok(true)
        ));
        assert!(matches!(associate_one(&state, "青嶺"), Ok(Ok(1))));
        state.flush_dirty();
        assert!(matches!(associate_one(&state, "高瀬"), Ok(Ok(1))));
        assert!(matches!(
            state.store_passages(CTX_A, one_passage("蔵の記録。")),
            Some(Ok(_))
        ));
        let mut shipper = Shipper::claim(
            local_store(&bucket),
            StorePath::default(),
            url_of(tag),
            writer.clone(),
            Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
            state,
            None,
            true,
        )
        .await
        .unwrap();
        shipper.cycle().await.unwrap();
        shipper.retire_generation().await;
        drop(shipper);
        let len_of = |lane: &str| {
            let file = writer.join(format!("{CTX_A}.{lane}"));
            std::fs::metadata(file).unwrap().len()
        };
        let with_both_logs = family_bytes(&writer);
        let passage_log = len_of("passages.wal.jsonl");
        let options = crate::registry::BootOptions {
            context_quotas: HashMap::from([(
                CTX_A.to_string(),
                crate::registry::ContextQuota {
                    storage_bytes: Some(1),
                    cache_bytes: None,
                },
            )]),
            ..crate::registry::BootOptions::default()
        };
        let state = AppState::boot_with(writer.clone(), usize::MAX, None, options).unwrap();
        let (without_logs, _) = state.storage_quota_refusal(CTX_A).unwrap();
        let with_passage_log = without_logs - len_of("passages.bin") + passage_log;
        drop(state);
        let _ = std::fs::remove_dir_all(&writer);
        let smallest = with_both_logs.min(with_passage_log).min(without_logs);
        (bucket, smallest)
    }

    /// Boots `target` lazily from `bucket`, under `ceiling` when given.
    /// [`real_family_bucket`]'s size is the sharpest one: a gate that
    /// misses any file of the family reads the context as under quota.
    async fn lazy_boot(
        tag: &str,
        bucket: &FsPath,
        target: &FsPath,
        ceiling: Option<u64>,
    ) -> AppState {
        lazy_boot_from(tag, &local_store(bucket), target, ceiling).await
    }

    /// [`lazy_boot`] over a store the test supplies.
    async fn lazy_boot_from(
        tag: &str,
        store: &Arc<dyn ObjectStore>,
        target: &FsPath,
        ceiling: Option<u64>,
    ) -> AppState {
        let hydrator = prepare(store, &StorePath::default(), &url_of(tag), target, false)
            .await
            .unwrap()
            .expect("an empty directory boots lazily");
        let state = AppState::boot_with(
            target.to_path_buf(),
            64 * 1024 * 1024,
            None,
            crate::registry::BootOptions {
                context_quotas: std::collections::HashMap::from([(
                    CTX_A.to_string(),
                    crate::registry::ContextQuota {
                        storage_bytes: ceiling,
                        cache_bytes: None,
                    },
                )]),
                hydrator: Some(hydrator),
                ..crate::registry::BootOptions::default()
            },
        )
        .unwrap();
        assert!(!target.join(format!("{CTX_A}.ctx")).exists());
        state
    }

    fn passage_refused_by_quota(state: &AppState) -> bool {
        matches!(
            state.store_passages(CTX_A, one_passage("新しい記録。")),
            Some(Err(crate::registry::PassagesWriteError::QuotaExceeded(_)))
        )
    }

    /// Every storage-quota gate must see a lazily booted family at its
    /// full size from the first write, not at the zero the boot scan
    /// measured before the files arrived.
    #[tokio::test]
    async fn a_lazy_boot_enforces_the_storage_quota_from_the_first_write() {
        let tag = "lazy-quota";
        let (bucket, ceiling) = real_family_bucket(tag).await;
        type Refused = fn(&AppState) -> bool;
        let gates: [(&str, Refused); 4] = [
            ("batch", |state| {
                state.storage_quota_refusal(CTX_A).is_some()
            }),
            ("associations", |state| {
                matches!(
                    associate_one(state, "花"),
                    Err(crate::registry::AccessError::QuotaExceeded(_))
                )
            }),
            ("passages", passage_refused_by_quota),
            ("annotation", |state| {
                matches!(
                    state.annotate(CTX_A, "a.md", None, "古い。".to_string(), None),
                    Some(Err(crate::registry::AnnotationWriteError::QuotaExceeded(_)))
                )
            }),
        ];
        for (gate, refused) in gates {
            let target = scratch(&format!("{tag}-{gate}"));
            let state = lazy_boot(tag, &bucket, &target, Some(ceiling)).await;

            assert!(refused(&state), "{gate}");

            let len_of = |lane: &str| {
                let file = target.join(format!("{CTX_A}.{lane}"));
                std::fs::metadata(file).unwrap().len()
            };
            for (snapshot, log) in [("ctx", "wal.jsonl"), ("passages.bin", "passages.wal.jsonl")] {
                assert!(len_of(snapshot) > 0, "{gate}: {snapshot}");
                assert_eq!(len_of(log), 0, "{gate}: {log}");
            }
            assert_eq!(
                state.storage_quota_refusal(CTX_A),
                Some((family_bytes(&target), ceiling)),
                "{gate}"
            );
            drop(state);
            let _ = std::fs::remove_dir_all(&target);
        }
        let _ = std::fs::remove_dir_all(&bucket);
    }

    /// A context with no ceiling has nothing to enforce, so the gate
    /// must not be what pulls its files down.
    #[tokio::test]
    async fn a_quota_check_without_a_ceiling_fetches_nothing() {
        let tag = "lazy-no-quota";
        let (bucket, _) = real_family_bucket(tag).await;
        let target = scratch(&format!("{tag}-target"));
        let state = lazy_boot(tag, &bucket, &target, None).await;

        assert_eq!(state.storage_quota_refusal(CTX_A), None);

        assert!(!target.join(format!("{CTX_A}.ctx")).exists());
        drop(state);
        let _ = std::fs::remove_dir_all(&target);
        let _ = std::fs::remove_dir_all(&bucket);
    }

    /// The bucket failing once must not open the gate: neither a write
    /// whose own load would fetch again and succeed, nor a passage
    /// write while only the graph's load is quarantined.
    #[tokio::test]
    async fn a_failed_fetch_never_lets_a_write_past_the_storage_quota() {
        let tag = "lazy-quota-outage";
        let (bucket, ceiling) = real_family_bucket(tag).await;
        let away = bucket.with_extension("away");
        let outage = |during: &dyn Fn()| {
            std::fs::rename(&bucket, &away).unwrap();
            during();
            std::fs::rename(&away, &bucket).unwrap();
        };

        let target = scratch(&format!("{tag}-write"));
        let state = lazy_boot(tag, &bucket, &target, Some(ceiling)).await;
        outage(&|| assert_eq!(state.storage_quota_refusal(CTX_A), None));
        assert!(matches!(
            associate_one(&state, "花"),
            Err(crate::registry::AccessError::Load(_))
        ));
        assert!(matches!(
            state.store_passages(CTX_A, one_passage("新しい記録。")),
            Some(Err(crate::registry::PassagesWriteError::Io(_)))
        ));
        drop(state);
        let _ = std::fs::remove_dir_all(&target);

        let target = scratch(&format!("{tag}-read"));
        let state = lazy_boot(tag, &bucket, &target, Some(1)).await;
        outage(&|| assert!(state.read_context(CTX_A, |_| ()).is_err()));
        assert!(passage_refused_by_quota(&state));
        assert!(target.join(format!("{CTX_A}.ctx")).exists());
        assert_eq!(
            state.storage_quota_refusal(CTX_A),
            Some((family_bytes(&target), 1))
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&target);
        let _ = std::fs::remove_dir_all(&bucket);
    }

    /// Fails the first read after `outage` is set, and only once the test
    /// has met `failing` twice: when the read starts, and to let it fail.
    #[derive(Debug)]
    struct OutageStore {
        inner: Arc<dyn ObjectStore>,
        outage: Arc<std::sync::atomic::AtomicBool>,
        failing: Arc<std::sync::Barrier>,
    }

    impl std::fmt::Display for OutageStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "OutageStore({})", self.inner)
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for OutageStore {
        async fn put_opts(
            &self,
            location: &StorePath,
            payload: object_store::PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &StorePath,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &StorePath,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            if self.outage.swap(false, std::sync::atomic::Ordering::SeqCst) {
                self.failing.wait();
                self.failing.wait();
                return Err(object_store::Error::Generic {
                    store: "outage",
                    source: "injected outage".into(),
                });
            }
            self.inner.get_opts(location, options).await
        }

        fn delete_stream(
            &self,
            locations: futures_util::stream::BoxStream<'static, object_store::Result<StorePath>>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<StorePath>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&StorePath>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&StorePath>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &StorePath,
            to: &StorePath,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    /// A write's fetch fails while a reader waits for the same family, and
    /// the reader's own retry lands it first. The write's failure is stale:
    /// it must neither open the quota gate over the now hot graph nor
    /// refuse the passages that are on disk.
    #[tokio::test]
    async fn a_fetch_failure_overtaken_by_a_readers_retry_is_dropped() {
        let tag = "lazy-quota-overtaken";
        let (bucket, ceiling) = real_family_bucket(tag).await;
        let target = scratch(&format!("{tag}-target"));
        let outage = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let failing = Arc::new(std::sync::Barrier::new(2));
        let store: Arc<dyn ObjectStore> = Arc::new(OutageStore {
            inner: local_store(&bucket),
            outage: Arc::clone(&outage),
            failing: Arc::clone(&failing),
        });
        let state = lazy_boot_from(tag, &store, &target, Some(ceiling)).await;
        outage.store(true, std::sync::atomic::Ordering::SeqCst);

        std::thread::scope(|scope| {
            let write = scope.spawn(|| associate_one(&state, "花"));
            failing.wait();
            let read = scope.spawn(|| state.read_context(CTX_A, |_| ()).is_ok());
            // The reader takes the entry lock, then waits for the fetch:
            // the write cannot record its failure before the reader is done.
            let deadline = Instant::now() + std::time::Duration::from_secs(60);
            let mut locked = state.entry_write_locked(CTX_A);
            while !locked && Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(1));
                locked = state.entry_write_locked(CTX_A);
            }
            // Before the assertion: a panic here waits for both threads,
            // and the write's fetch waits for this.
            failing.wait();
            assert!(locked, "the reader never locked");
            assert!(read.join().unwrap(), "the reader's retry lands");
            assert!(matches!(
                write.join().unwrap(),
                Err(crate::registry::AccessError::QuotaExceeded(_))
            ));
        });

        assert_eq!(
            state.storage_quota_refusal(CTX_A),
            Some((family_bytes(&target), ceiling))
        );
        assert!(matches!(
            state.lookup_passages(CTX_A, &["a.md".to_string()]),
            Some(Ok(_))
        ));
        drop(state);
        let _ = std::fs::remove_dir_all(&target);
        let _ = std::fs::remove_dir_all(&bucket);
    }

    #[tokio::test]
    async fn the_takeover_guard_demands_intent_only_while_the_writer_may_live() {
        let (bucket, _writer) = shipped_bucket("guard", false).await;
        let store = local_store(&bucket);
        let url = url_of("guard");

        // Un-retired and freshly alive: an empty-directory boot must
        // state its intent…
        let target = scratch("guard-target");
        let error = prepare(&store, &StorePath::default(), &url, &target, false)
            .await
            .expect_err("deposing a live writer needs intent");
        assert!(error.to_string().contains("take-over"), "{error}");

        // …and with it, the takeover proceeds.
        let taken = prepare(&store, &StorePath::default(), &url, &target, true)
            .await
            .unwrap();
        assert!(taken.is_some());

        // A crashed writer ages out of the guard: no retired marker,
        // but the fence and heartbeat are past the grace.
        let aged_target = scratch("guard-aged");
        age(
            &bucket.join("fence").join(format!("{:020}", 1)),
            ship::TAKEOVER_GRACE.as_secs(),
        );
        age(
            &bucket.join("gen-00000000000000000001").join("heartbeat"),
            ship::TAKEOVER_GRACE.as_secs(),
        );
        let aged = prepare(&store, &StorePath::default(), &url, &aged_target, false)
            .await
            .unwrap();
        assert!(aged.is_some(), "a stale generation is claimable freely");

        // A cleanly retired generation never guards at all.
        let (retired_bucket, _writer) = shipped_bucket("guard-retired", true).await;
        let retired_target = scratch("guard-retired-target");
        let retired = prepare(
            &local_store(&retired_bucket),
            &StorePath::default(),
            &url_of("guard-retired"),
            &retired_target,
            false,
        )
        .await
        .unwrap();
        assert!(retired.is_some());

        for dir in [bucket, target, aged_target, retired_bucket, retired_target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_writer_that_never_hydrated_contests_a_newer_claim_only_when_told_to() {
        let tag = "fenced-writer";
        let (bucket, writer) = shipped_bucket(tag, false).await;
        let successor = scratch("fenced-writer-successor");
        ship_generation_2(&bucket, &successor, tag).await;
        let unshipped = writer.join(format!("{CTX_B}.ctx"));
        std::fs::write(&unshipped, b"acknowledged here only").unwrap();

        for (take_over, boots) in [(false, false), (true, true)] {
            let plan = prepare(
                &local_store(&bucket),
                &StorePath::default(),
                &url_of(tag),
                &writer,
                take_over,
            )
            .await;
            match plan {
                Ok(plan) => assert!(boots && plan.is_none()),
                Err(error) => assert!(
                    !boots && error.to_string().contains("--take-over"),
                    "{error}"
                ),
            }
        }
        assert_eq!(
            std::fs::read(&unshipped).unwrap(),
            b"acknowledged here only"
        );

        for dir in [bucket, writer, successor] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_unreachable_bucket_refuses_only_directories_that_cache_it() {
        let url = url_of("cache-unreachable");
        let (unreachable, gone) = unreachable_store("cache-unreachable-bucket");

        for (claimed_generation, hydrated_from, boots) in [
            (Some(2), None, true),
            (Some(2), Some(1), false),
            (None, None, false),
        ] {
            let target = scratch("cache-unreachable-target");
            std::fs::write(target.join("ctx_a.ctx"), b"local data").unwrap();
            ship::write_replication_record(
                &target,
                &ship::ReplicationRecord {
                    url: url.clone(),
                    claimed_generation,
                    claim_id: None,
                    claims_since: None,
                    hydrated_from,
                    hydrated_manifest: None,
                    hydration_landed: false,
                    pending_claim: None,
                },
            )
            .unwrap();
            let case = format!("claimed {claimed_generation:?}, hydrated from {hydrated_from:?}");
            match prepare(&unreachable, &StorePath::default(), &url, &target, false).await {
                Ok(plan) => assert!(boots && plan.is_none(), "{case}"),
                Err(error) => assert!(
                    !boots && error.to_string().contains("no independent truth to serve"),
                    "{case}: {error}"
                ),
            }
            let _ = std::fs::remove_dir_all(&target);
        }
        let _ = std::fs::remove_file(&gone);
    }

    #[tokio::test]
    async fn an_emptied_writer_cut_off_while_hydrating_hydrates_again() {
        let tag = "emptied-writer";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let landed_first = "0.group";
        std::fs::write(writer.join(landed_first), b"{}").unwrap();
        ship_generation_2(&bucket, &writer, tag).await;
        let target = scratch("emptied-writer-target");
        claim_generation(1, &bucket, &target, tag, None);
        let cut_off: Arc<dyn ObjectStore> = Arc::new(PermanentGetFailStore {
            inner: local_store(&bucket),
            fails_on: published_key(&bucket, 2, &format!("{CTX_A}.meta.json")),
            attempts: Arc::default(),
        });
        prepare(
            &cut_off,
            &StorePath::default(),
            &url_of(tag),
            &target,
            false,
        )
        .await
        .unwrap_err();
        assert!(target.join(landed_first).exists());

        let resumed = prepared(&bucket, &target, tag).await.unwrap();
        assert_eq!(resumed.context_stems(), [CTX_A]);

        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A record that EXISTS but cannot be parsed must refuse the boot,
    /// never be read as "absent": absent means pre-#128 independent
    /// truth, and a half-hydrated cache booted under that posture
    /// hides every not-yet-localized `context` and forks the lineage on
    /// the next claim.
    #[tokio::test]
    async fn a_corrupt_replication_record_refuses_the_boot() {
        let (bucket, _writer) = shipped_bucket("corrupt-record", true).await;
        let store = local_store(&bucket);
        let url = url_of("corrupt-record");
        let target = scratch("corrupt-record-target");
        std::fs::write(target.join("ctx_a.ctx"), b"locally cached bytes").unwrap();
        std::fs::write(target.join(ship::REPLICATION_RECORD), b"{ rotted").unwrap();

        let error = prepare(&store, &StorePath::default(), &url, &target, false)
            .await
            .expect_err("a corrupt record must not demote the directory to pre-#128 truth");
        assert!(error.to_string().contains("cannot be parsed"), "{error}");

        let error = prepare_replica(&store, &StorePath::default(), &url, &target)
            .await
            .expect_err("a replica boot refuses the same corrupt record");
        assert!(error.to_string().contains("cannot be parsed"), "{error}");

        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_warm_restart_boots_local_and_a_moved_lineage_reverifies_the_cache() {
        let (bucket, _writer) = shipped_bucket("warm", true).await;
        let store = local_store(&bucket);
        let url = url_of("warm");
        let target = scratch("warm-target");

        // Hydrate once, then pretend our shipper claimed generation 2
        // (what a real serve does right after).
        let hydrator = prepare(&store, &StorePath::default(), &url, &target, false)
            .await
            .unwrap()
            .expect("hydrates");
        hydrator.ensure_context(CTX_A).unwrap();
        std::fs::write(bucket.join("fence").join(format!("{:020}", 2)), b"{}").unwrap();
        ship::write_replication_record(
            &target,
            &ship::ReplicationRecord {
                url: url.clone(),
                claimed_generation: Some(2),
                claim_id: None,
                claims_since: None,
                hydrated_from: Some(1),
                hydrated_manifest: None,
                hydration_landed: false,
                pending_claim: None,
            },
        )
        .unwrap();

        // The bucket's newest writer is us: no verification, no guard.
        let warm = prepare(&store, &StorePath::default(), &url, &target, false)
            .await
            .unwrap();
        assert!(warm.is_none(), "the lineage's own tip boots as before");

        // A third claim by someone else moves the lineage on; the
        // cache must re-verify (behind the guard, since that claim is
        // fresh and un-retired).
        std::fs::write(bucket.join("fence").join(format!("{:020}", 3)), b"{}").unwrap();
        let error = prepare(&store, &StorePath::default(), &url, &target, false)
            .await
            .expect_err("a fresh foreign claim guards even a cache-mode boot");
        assert!(error.to_string().contains("take-over"), "{error}");
        let reverify = prepare(&store, &StorePath::default(), &url, &target, true)
            .await
            .unwrap();
        assert!(
            reverify.is_some(),
            "a cache whose lineage moved on re-verifies instead of trusting local files"
        );

        let _ = std::fs::remove_dir_all(&bucket);
        let _ = std::fs::remove_dir_all(&target);
    }

    fn boot_hydrating(dir: &FsPath, hydrator: Arc<Hydrator>) -> io::Result<AppState> {
        AppState::boot_with(
            dir.to_path_buf(),
            64 * 1024 * 1024,
            None,
            crate::registry::BootOptions {
                hydrator: Some(hydrator),
                ..crate::registry::BootOptions::default()
            },
        )
    }

    #[tokio::test]
    async fn a_rename_and_a_patch_made_before_the_family_landed_survive_its_hydration() {
        let (bucket, _writer) = shipped_bucket("pending-edit", true).await;
        let target = scratch("pending-edit-target");
        let hydrator = prepare(
            &local_store(&bucket),
            &StorePath::default(),
            &url_of("pending-edit"),
            &target,
            false,
        )
        .await
        .unwrap()
        .unwrap();
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        state.rename_context(CTX_A, "renamed").ok().unwrap();
        state
            .update_meta(CTX_A, Some("patched".into()), None, None, None)
            .unwrap()
            .unwrap();
        assert!(!hydrator.is_settled(CTX_A));

        hydrator.ensure_context(CTX_A).unwrap();
        let on_disk: serde_json::Value = serde_json::from_slice(
            &std::fs::read(target.join(format!("{CTX_A}.meta.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(on_disk["name"], "renamed");
        assert_eq!(on_disk["description"], "patched");
        drop(state);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn plant_vectors(writer: &FsPath) {
        use crate::embedding::{PassageKey, PassageVectorStore, VectorStore};

        let mut glosses = VectorStore {
            model: "good".to_string(),
            ..VectorStore::default()
        };
        glosses
            .concepts
            .insert("a".to_string(), (1, vec![1.0, 0.0]));
        glosses
            .save(&writer.join(format!("{CTX_A}.vectors.bin")))
            .unwrap();
        let mut passages = PassageVectorStore::new("good");
        let key = PassageKey {
            source: "doc".to_string(),
            index: 0,
            hash: 1,
            question_hash: None,
        };
        passages.push(key, vec![1.0, 0.0]);
        passages
            .save(&writer.join(format!("{CTX_A}.pvectors.bin")))
            .unwrap();
    }

    #[tokio::test]
    async fn vectors_that_landed_once_are_read_locally_while_a_newer_family_is_out_of_reach() {
        let writer = scratch("landed-vectors-writer");
        plant_vectors(&writer);
        let bucket = ship_ctx_a("landed-vectors", &writer, true).await;
        let target = scratch("landed-vectors-target");
        let hydrator = prepared(&bucket, &target, "landed-vectors").await.unwrap();
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        hydrator.ensure_context(CTX_A).unwrap();

        let current = hydrator.inner.lock().target.clone().unwrap();
        let mut newer = current.manifest.clone();
        newer.files.get_mut(&format!("{CTX_A}.ctx")).unwrap().crc ^= 1;
        let report = hydrator.retarget(1, current.root.clone(), newer.clone());
        assert_eq!(report.stale, vec![CTX_A.to_string()]);
        let out_of_reach = scratch("landed-vectors-outage").join("bucket");
        std::fs::rename(&bucket, &out_of_reach).unwrap();

        let status = state.embeddings_status(CTX_A).unwrap();
        assert_eq!(status.glosses.map(|stored| stored.concepts), Some(1));
        assert_eq!(status.passages.map(|stored| stored.rows), Some(1));

        hydrator.retarget(2, current.root.clone(), Manifest::default());
        hydrator.retarget(3, current.root.clone(), newer);
        assert!(hydrator.ensure_landed_once(CTX_A).is_err());

        let restarted = Hydrator::unprovisioned(
            local_store(&out_of_reach),
            target.clone(),
            LanePolicy::KeepAckedTail,
        );
        restarted.retarget(1, current.root, current.manifest);
        assert!(restarted.ensure_landed_once(CTX_A).is_ok());
        assert!(!restarted.is_settled(CTX_A));
        drop(state);
        for dir in [writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_embeddings_status_before_the_family_landed_hides_no_shipped_vectors() {
        let writer = scratch("status-first-writer");
        plant_vectors(&writer);
        let bucket = ship_ctx_a("status-first", &writer, true).await;

        let target = scratch("status-first-target");
        let hydrator = prepared(&bucket, &target, "status-first").await.unwrap();
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        let out_of_reach = scratch("status-first-outage").join("bucket");
        std::fs::rename(&bucket, &out_of_reach).unwrap();
        let unknown = state.embeddings_status(CTX_A).unwrap();
        assert!(unknown.glosses.is_none() && unknown.passages.is_none());
        std::fs::rename(&out_of_reach, &bucket).unwrap();
        assert!(!hydrator.is_settled(CTX_A));

        state.age_load_failures("ctx_a", crate::registry::LOAD_FAILURE_RETRY);
        let status = state.embeddings_status(CTX_A).unwrap();
        assert_eq!(status.glosses.map(|stored| stored.concepts), Some(1));
        assert_eq!(status.passages.map(|stored| stored.rows), Some(1));
        drop(state);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    async fn try_prepared(
        bucket: &FsPath,
        target: &FsPath,
        tag: &str,
    ) -> io::Result<Option<Arc<Hydrator>>> {
        prepare(
            &local_store(bucket),
            &StorePath::default(),
            &url_of(tag),
            target,
            false,
        )
        .await
    }

    async fn prepared(bucket: &FsPath, target: &FsPath, tag: &str) -> Option<Arc<Hydrator>> {
        try_prepared(bucket, target, tag).await.unwrap()
    }

    fn claim_generation(
        generation: u64,
        bucket: &FsPath,
        target: &FsPath,
        tag: &str,
        from: Option<u64>,
    ) {
        std::fs::write(
            bucket.join("fence").join(format!("{generation:020}")),
            b"{}",
        )
        .unwrap();
        ship::write_replication_record(
            target,
            &ship::ReplicationRecord {
                url: url_of(tag),
                claimed_generation: Some(generation),
                claim_id: None,
                claims_since: None,
                hydrated_from: from,
                hydrated_manifest: None,
                hydration_landed: false,
                pending_claim: None,
            },
        )
        .unwrap();
    }

    #[tokio::test]
    async fn a_restart_resumes_an_unfinished_hydration_and_keeps_local_work() {
        let (bucket, writer) = shipped_bucket("resume", true).await;
        let target = scratch("resume-target");
        prepared(&bucket, &target, "resume").await.unwrap();
        claim_generation(2, &bucket, &target, "resume", Some(1));
        let meta = target.join(format!("{CTX_A}.meta.json"));
        let renamed = meta_json(CTX_A, "renamed", "patched");
        std::fs::write(&meta, &renamed).unwrap();
        std::fs::write(target.join("created-since.ctx"), b"local only").unwrap();
        let lane = format!("{CTX_A}.wal.jsonl");
        std::fs::copy(writer.join(&lane), target.join(&lane)).unwrap();

        let resumed = prepared(&bucket, &target, "resume")
            .await
            .expect("a family is still owed, so the restart must keep hydrating");
        assert_eq!(resumed.context_stems(), [CTX_A.to_string()]);
        assert!(!resumed.drained());
        assert!(
            target.join(&lane).exists(),
            "a log that landed before the cut is reused, not fetched again"
        );

        resumed.ensure_context(CTX_A).unwrap();
        assert_eq!(
            std::fs::read(target.join(format!("{CTX_A}.ctx"))).unwrap(),
            b"image-v1"
        );
        assert_eq!(std::fs::read_to_string(&meta).unwrap(), renamed);
        assert_eq!(
            std::fs::read(target.join("created-since.ctx")).unwrap(),
            b"local only"
        );
        assert!(resumed.drained());

        std::fs::write(target.join(format!("{CTX_A}.ctx")), b"flushed since").unwrap();
        assert!(
            prepared(&bucket, &target, "resume").await.is_none(),
            "nothing is owed any more: local disk is the whole truth"
        );
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_restart_before_the_first_claim_keeps_local_work() {
        let tag = "unclaimed";
        let (bucket, _writer) = shipped_bucket(tag, true).await;
        let target = scratch("unclaimed-target");
        prepared(&bucket, &target, tag).await.unwrap();
        let meta = target.join(format!("{CTX_A}.meta.json"));
        let renamed = meta_json(CTX_A, "renamed", "patched");
        std::fs::write(&meta, &renamed).unwrap();
        let created = target.join("created-since.ctx");
        std::fs::write(&created, b"local only").unwrap();

        let resumed = prepared(&bucket, &target, tag)
            .await
            .expect("a family is still owed");
        assert_eq!(resumed.context_stems(), [CTX_A]);
        resumed.ensure_context(CTX_A).unwrap();
        let image = target.join(format!("{CTX_A}.ctx"));
        assert_eq!(std::fs::read(&image).unwrap(), b"image-v1");
        std::fs::write(&image, b"flushed since").unwrap();

        assert!(prepared(&bucket, &target, tag).await.is_none());
        assert_eq!(std::fs::read_to_string(&meta).unwrap(), renamed);
        assert_eq!(std::fs::read(&created).unwrap(), b"local only");
        assert_eq!(std::fs::read(&image).unwrap(), b"flushed since");
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn cut_off_claim(generation: u64, bucket: &FsPath, target: &FsPath, tag: &str) {
        cut_off_bid(generation, bucket, target, tag, false);
    }

    fn cut_off_bid(
        generation: u64,
        bucket: &FsPath,
        target: &FsPath,
        tag: &str,
        before_serving: bool,
    ) {
        let id = format!("claim-of-{generation}");
        std::fs::write(
            bucket.join("fence").join(format!("{generation:020}")),
            serde_json::to_vec(&serde_json::json!({
                "generation": generation,
                "holder": "host#1",
                "claimed_at_epoch_secs": 0,
                "claim_id": id,
            }))
            .unwrap(),
        )
        .unwrap();
        let before = ship::read_replication_record(target)
            .unwrap()
            .unwrap_or_else(ship::ReplicationRecord::of_no_bucket);
        ship::write_replication_record(
            target,
            &ship::ReplicationRecord {
                pending_claim: Some(ship::PendingClaim {
                    url: url_of(tag),
                    id,
                    first_bid: 2,
                    before_serving,
                }),
                ..before
            },
        )
        .unwrap();
    }

    #[tokio::test]
    async fn a_claim_cut_off_before_it_was_recorded_keeps_local_work() {
        for complete in [false, true] {
            let tag = format!("cut-off-claim-{complete}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let target = scratch(&format!("{tag}-target"));
            let hydrator = prepared(&bucket, &target, &tag).await.unwrap();
            hydrator.ensure_context(CTX_A).unwrap();
            if complete {
                ship_generation_2(&bucket, &writer, &tag).await;
            }
            cut_off_claim(2, &bucket, &target, &tag);
            let created = target.join("created-since.ctx");
            std::fs::write(&created, b"local only").unwrap();

            assert!(prepared(&bucket, &target, &tag).await.is_none());
            assert_eq!(std::fs::read(&created).unwrap(), b"local only");

            let error = prepare_replica(
                &local_store(&bucket),
                &StorePath::default(),
                &url_of(&tag),
                &target,
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains("newest writer"), "{error}");
            assert!(created.exists());
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn the_very_first_claim_cut_off_before_it_was_recorded_needs_no_take_over() {
        let tag = "cut-off-first-claim";
        let bucket = scratch(&format!("{tag}-bucket"));
        std::fs::create_dir_all(bucket.join("fence")).unwrap();
        let target = scratch(&format!("{tag}-target"));
        let image = target.join(format!("{CTX_A}.ctx"));
        std::fs::write(&image, b"local only").unwrap();
        cut_off_claim(2, &bucket, &target, tag);

        assert!(prepared(&bucket, &target, tag).await.is_none());
        assert_eq!(std::fs::read(&image).unwrap(), b"local only");
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_unrecorded_claim_does_not_vouch_against_a_newer_writer() {
        let tag = "cut-off-overtaken";
        let (bucket, _writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        prepared(&bucket, &target, tag).await.unwrap();
        cut_off_claim(3, &bucket, &target, tag);
        std::fs::write(bucket.join("fence").join(format!("{:020}", 4)), b"{}").unwrap();

        let error = try_prepared(&bucket, &target, tag).await.unwrap_err();
        assert!(error.to_string().contains("--take-over"), "{error}");
        let store = local_store(&bucket);
        let on_disk = ship::read_replication_record(&target).unwrap();
        let newest = ship::newest_fence(&store, &StorePath::default())
            .await
            .unwrap()
            .unwrap();
        let own = own_landed_claim(
            &store,
            &StorePath::default(),
            &url_of(tag),
            on_disk.as_ref(),
            newest,
        )
        .await
        .unwrap();
        assert_eq!(own.unwrap().claimed_generation, Some(3));
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_unrecorded_first_claim_makes_a_former_replica_directory_a_writers_own() {
        let tag = "cut-off-former-replica";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        ship_generation_2(&bucket, &writer, tag).await;
        let target = scratch(&format!("{tag}-target"));
        ship::write_replication_record(
            &target,
            &ship::ReplicationRecord {
                url: url_of(tag),
                ..ship::ReplicationRecord::of_no_bucket()
            },
        )
        .unwrap();
        cut_off_claim(2, &bucket, &target, tag);
        ship_generation_3_over(&bucket);
        let created = target.join("created-since.ctx");
        std::fs::write(&created, b"local only").unwrap();

        for (take_over, boots) in [(false, false), (true, true)] {
            let plan = prepare(
                &local_store(&bucket),
                &StorePath::default(),
                &url_of(tag),
                &target,
                take_over,
            )
            .await;
            assert_eq!(plan.is_ok(), boots);
            assert_eq!(std::fs::read(&created).unwrap(), b"local only");
        }
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    type Interruption = Box<dyn FnOnce() -> object_store::Result<()> + Send>;

    struct InterruptedStore {
        inner: Arc<dyn ObjectStore>,
        at: StorePath,
        interruption: Arc<Mutex<Option<Interruption>>>,
    }

    impl InterruptedStore {
        fn interrupt_at(&self, location: &StorePath) -> object_store::Result<()> {
            if *location != self.at {
                return Ok(());
            }
            let interruption = self.interruption.lock().take();
            interruption.map_or(Ok(()), |interruption| interruption())
        }
    }

    impl std::fmt::Debug for InterruptedStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{self}")
        }
    }

    impl std::fmt::Display for InterruptedStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "InterruptedStore({})", self.inner)
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for InterruptedStore {
        async fn put_opts(
            &self,
            location: &StorePath,
            payload: object_store::PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.interrupt_at(location)?;
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &StorePath,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &StorePath,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            let opened = self.inner.get_opts(location, options).await;
            self.interrupt_at(location)?;
            opened
        }

        fn delete_stream(
            &self,
            locations: futures_util::stream::BoxStream<'static, object_store::Result<StorePath>>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<StorePath>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&StorePath>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&StorePath>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &StorePath,
            to: &StorePath,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    #[derive(Debug)]
    struct StalledStore {
        inner: Arc<dyn ObjectStore>,
        at: StorePath,
        stalled: Arc<std::sync::atomic::AtomicBool>,
    }

    impl std::fmt::Display for StalledStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "StalledStore({})", self.inner)
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for StalledStore {
        async fn put_opts(
            &self,
            location: &StorePath,
            payload: object_store::PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &StorePath,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &StorePath,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            if *location == self.at && self.stalled.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            self.inner.get_opts(location, options).await
        }

        fn delete_stream(
            &self,
            locations: futures_util::stream::BoxStream<'static, object_store::Result<StorePath>>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<StorePath>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&StorePath>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&StorePath>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &StorePath,
            to: &StorePath,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    fn interrupted_at(
        bucket: &FsPath,
        at: StorePath,
        interruption: impl FnOnce() -> object_store::Result<()> + Send + 'static,
    ) -> Arc<dyn ObjectStore> {
        Arc::new(InterruptedStore {
            inner: local_store(bucket),
            at,
            interruption: Arc::new(Mutex::new(Some(Box::new(interruption)))),
        })
    }

    fn interrupting_claim(
        bucket: &FsPath,
        generation: u64,
        interruption: impl FnOnce() -> object_store::Result<()> + Send + 'static,
    ) -> Arc<dyn ObjectStore> {
        let fence = ship::fence_key(&StorePath::default(), generation);
        interrupted_at(bucket, fence, interruption)
    }

    fn unfinish_baseline(
        bucket: &FsPath,
        generation: u64,
    ) -> impl FnOnce() -> object_store::Result<()> + Send + 'static {
        let complete = bucket.join(format!("gen-{generation:020}/complete"));
        let unfinished = bucket.join(format!("complete-of-{generation}"));
        std::fs::rename(&complete, &unfinished).unwrap();
        move || {
            std::fs::rename(unfinished, complete).unwrap();
            Ok(())
        }
    }

    async fn claimed_at_boot(
        store: &Arc<dyn ObjectStore>,
        target: &FsPath,
        tag: &str,
        take_over: bool,
    ) -> io::Result<(Option<Arc<Hydrator>>, Option<u64>)> {
        let root = StorePath::default();
        let prepared = prepare_and_claim(store, &root, &url_of(tag), target, take_over).await?;
        let claimed = prepared.claimed.map(|claim| claim.generation);
        Ok((prepared.hydrator, claimed))
    }

    async fn replica_at_boot(
        store: &Arc<dyn ObjectStore>,
        target: &FsPath,
        tag: &str,
    ) -> io::Result<(Arc<Hydrator>, std::fs::File)> {
        lock_and_prepare_replica(store, &StorePath::default(), &url_of(tag), target).await
    }

    async fn claimed_while_serving(
        store: &Arc<dyn ObjectStore>,
        target: &FsPath,
        tag: &str,
    ) -> Result<Shipper, ship::ShipError> {
        Shipper::claim(
            Arc::clone(store),
            StorePath::default(),
            url_of(tag),
            target.to_path_buf(),
            Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
            AppState::boot(scratch(&format!("{tag}-serving")), usize::MAX, None).unwrap(),
            None,
            true,
        )
        .await
    }

    fn recorded(target: &FsPath) -> ship::ReplicationRecord {
        ship::read_replication_record(target).unwrap().unwrap()
    }

    fn newest_fence_in(bucket: &FsPath) -> u64 {
        std::fs::read_dir(bucket.join("fence"))
            .unwrap()
            .map(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap()
            })
            .max()
            .unwrap()
    }

    #[tokio::test]
    async fn a_baseline_finished_before_the_claim_is_hydrated_too() {
        let tag = "displaced-baseline";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"late").unwrap();
        ship_generation_2(&bucket, &writer, tag).await;
        let store = interrupting_claim(&bucket, 3, unfinish_baseline(&bucket, 2));
        let target = scratch(&format!("{tag}-target"));

        let (hydrator, claimed) = claimed_at_boot(&store, &target, tag, true).await.unwrap();

        assert_eq!(claimed, Some(3));
        let hydrator = hydrator.unwrap();
        assert_eq!(hydrator.context_stems(), [CTX_A, CTX_B]);
        hydrator.ensure_context(CTX_B).unwrap();
        assert_eq!(
            std::fs::read(target.join(format!("{CTX_B}.ctx"))).unwrap(),
            b"late"
        );
        let record = recorded(&target);
        assert_eq!(record.claimed_generation, Some(3));
        assert_eq!(record.hydrated_from, Some(2));
        assert_eq!(record.pending_claim, None);
        assert_eq!(newest_fence_in(&bucket), 3);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn the_first_baseline_finished_before_the_claim_is_not_replaced_by_an_empty_one() {
        let tag = "displaced-first-baseline";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let store = interrupting_claim(&bucket, 2, unfinish_baseline(&bucket, 1));
        let target = scratch(&format!("{tag}-target"));

        let (hydrator, claimed) = claimed_at_boot(&store, &target, tag, true).await.unwrap();

        assert_eq!(claimed, Some(2));
        assert_eq!(hydrator.unwrap().context_stems(), [CTX_A]);
        assert_eq!(recorded(&target).hydrated_from, Some(1));
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_former_writers_log_survives_the_second_hydration() {
        let tag = "displaced-tail";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        let base = Some(("base", 3));
        for generation in [1, 2] {
            lay_flushed_generation(&bucket, generation, Lane::Graph, base);
            unlist_log(&bucket, generation, Lane::Graph);
        }
        let tail = lay_former_writer(&bucket, &target, tag, Lane::Graph, base, 4);
        let shipping = bucket.clone();
        let store = interrupting_claim(&bucket, 3, move || {
            let group = b"{}";
            std::fs::write(shipping.join(format!("gen-{:020}/files/0.group", 2)), group).unwrap();
            edit_manifest(&shipping, 2, |manifest| {
                let entry = ManifestFile::of(group);
                manifest.files.insert("0.group".to_string(), entry);
            });
            Ok(())
        });

        let (hydrator, claimed) = claimed_at_boot(&store, &target, tag, true).await.unwrap();

        assert_eq!(claimed, Some(3));
        assert!(target.join("0.group").exists());
        hydrator.unwrap().ensure_context(CTX_A).unwrap();
        assert_tail(&target, Lane::Graph, &tail, true, tag);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_second_hydration_cut_off_is_finished_by_the_next_start_without_a_take_over() {
        let tag = "displaced-cut-off";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        std::fs::write(
            writer.join(format!("{CTX_B}.meta.json")),
            meta_json(CTX_B, "ctx_b", "d"),
        )
        .unwrap();
        std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"late").unwrap();
        ship_generation_2(&bucket, &writer, tag).await;
        let sidecar = published_path(&bucket, 2, &format!("{CTX_B}.meta.json"));
        let intact = std::fs::read(&sidecar).unwrap();
        std::fs::write(&sidecar, b"rotten").unwrap();
        let store = interrupting_claim(&bucket, 3, unfinish_baseline(&bucket, 2));
        let target = scratch(&format!("{tag}-target"));
        std::fs::remove_file(bucket.join(format!("gen-{:020}/retired", 2))).unwrap();
        claimed_at_boot(&store, &target, tag, true)
            .await
            .expect_err("a shared file of the second hydration cannot be verified");
        assert_eq!(newest_fence_in(&bucket), 3);
        assert!(bucket.join(format!("gen-{:020}/retired", 3)).exists());
        std::fs::write(&sidecar, intact).unwrap();

        let (hydrator, claimed) = claimed_at_boot(&local_store(&bucket), &target, tag, false)
            .await
            .expect("the newest claim is this directory's own");

        assert_eq!(claimed, Some(4));
        assert_eq!(hydrator.unwrap().context_stems(), [CTX_A, CTX_B]);
        assert_eq!(recorded(&target).hydrated_from, Some(2));
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_claim_cut_off_after_another_writer_shipped_is_no_warm_restart() {
        for empty in [false, true] {
            let tag = format!("displaced-unverified-{empty}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let target = scratch(&format!("{tag}-target"));
            let mut claim = 2;
            if empty {
                std::fs::write(target.join(".taguru.tmp1-1"), b"").unwrap();
            } else {
                prepared(&bucket, &target, &tag).await.unwrap();
                ship_generation_2(&bucket, &writer, &tag).await;
                claim = 3;
            }
            cut_off_bid(claim, &bucket, &target, &tag, true);

            let hydrator = prepared(&bucket, &target, &tag)
                .await
                .expect("the bucket holds a state this directory never landed");

            assert_eq!(hydrator.generation(), Some(claim - 1));
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn an_unrecorded_claim_that_shipped_is_recorded_and_keeps_local_work() {
        let tag = "displaced-own-generation";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        let hydrator = prepared(&bucket, &target, tag).await.unwrap();
        hydrator.ensure_context(CTX_A).unwrap();
        ship_generation_2(&bucket, &writer, tag).await;
        cut_off_claim(2, &bucket, &target, tag);
        let created = target.join("created-since.ctx");
        std::fs::write(&created, b"local only").unwrap();

        let (hydrator, claimed) = claimed_at_boot(&local_store(&bucket), &target, tag, false)
            .await
            .unwrap();

        assert!(hydrator.is_none());
        assert_eq!(claimed, None);
        let shipper = claimed_while_serving(&local_store(&bucket), &target, tag).await;
        drop(shipper.unwrap());
        assert_eq!(newest_fence_in(&bucket), 3);
        assert_eq!(std::fs::read(&created).unwrap(), b"local only");
        assert_eq!(recorded(&target).claims_since, Some(2));
        assert_eq!(recorded(&target).pending_claim, None);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn only_a_boot_that_takes_its_state_from_the_bucket_claims() {
        let tag = "claims-once";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let store = local_store(&bucket);
        let target = scratch(&format!("{tag}-target"));
        let (hydrator, claimed) = claimed_at_boot(&store, &target, tag, false).await.unwrap();
        assert_eq!(claimed, Some(2));
        hydrator.unwrap().ensure_context(CTX_A).unwrap();

        for take_over in [false, true] {
            let (hydrator, claimed) = claimed_at_boot(&store, &target, tag, take_over)
                .await
                .unwrap();
            assert!(hydrator.is_none() && claimed.is_none());
        }
        let (hydrator, claimed) = claimed_at_boot(&store, &writer, tag, true).await.unwrap();
        assert!(hydrator.is_none() && claimed.is_none());
        assert_eq!(newest_fence_in(&bucket), 2);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_cache_with_an_older_claim_claims_before_it_serves() {
        let tag = "displaced-older-claim";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        prepared(&bucket, &target, tag).await.unwrap();
        claim_as_recorded(2, &bucket, &target, tag);
        std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"late").unwrap();
        ship_generation_2(&bucket, &writer, tag).await;
        let store = interrupting_claim(&bucket, 4, unfinish_baseline(&bucket, 3));

        let (hydrator, claimed) = claimed_at_boot(&store, &target, tag, true).await.unwrap();

        assert_eq!(claimed, Some(4));
        assert_eq!(hydrator.unwrap().context_stems(), [CTX_A, CTX_B]);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_hydration_that_could_not_boot_makes_no_claim() {
        let tag = "claims-unusable";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"copied").unwrap();
        std::fs::write(
            writer.join(format!("{CTX_B}.meta.json")),
            meta_json(CTX_A, "ctx_a", "d"),
        )
        .unwrap();
        ship_generation_2(&bucket, &writer, tag).await;
        let target = scratch(&format!("{tag}-target"));

        let error = claimed_at_boot(&local_store(&bucket), &target, tag, false)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("not its own stem"), "{error}");
        assert_eq!(newest_fence_in(&bucket), 2);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_boot_claim_whose_answer_was_lost_is_verified_before_serving() {
        let tag = "displaced-lost-answer";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"late").unwrap();
        ship_generation_2(&bucket, &writer, tag).await;
        let finish_baseline = unfinish_baseline(&bucket, 2);
        let target = scratch(&format!("{tag}-target"));
        let (landed, recorded_at) = (bucket.clone(), target.clone());
        let store = interrupting_claim(&bucket, 3, move || {
            finish_baseline()?;
            let pending = recorded(&recorded_at).pending_claim.unwrap();
            let fence = serde_json::json!({
                "generation": 3,
                "holder": "host#1",
                "claimed_at_epoch_secs": 0,
                "claim_id": pending.id,
            });
            std::fs::write(
                landed.join("fence").join(format!("{:020}", 3)),
                fence.to_string(),
            )
            .unwrap();
            Err(object_store::Error::Generic {
                store: "test",
                source: "the answer was lost".into(),
            })
        });

        let (hydrator, claimed) = claimed_at_boot(&store, &target, tag, true).await.unwrap();

        assert_eq!(claimed, Some(3));
        assert_eq!(hydrator.unwrap().context_stems(), [CTX_A, CTX_B]);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn unwritable_fence(bucket: &FsPath, generation: u64) -> Arc<dyn ObjectStore> {
        interrupting_claim(bucket, generation, || {
            Err(object_store::Error::NotImplemented {
                operation: "put".to_string(),
                implementer: "test".to_string(),
            })
        })
    }

    #[tokio::test]
    async fn an_empty_directory_does_not_serve_before_it_holds_a_claim() {
        let tag = "empty-unclaimed";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let finish_baseline = unfinish_baseline(&bucket, 1);
        let target = scratch(&format!("{tag}-target"));

        let error = claimed_at_boot(&unwritable_fence(&bucket, 2), &target, tag, true)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("cannot claim"), "{error}");

        finish_baseline().unwrap();
        let (hydrator, claimed) = claimed_at_boot(&local_store(&bucket), &target, tag, false)
            .await
            .unwrap();
        assert_eq!(claimed, Some(2));
        assert_eq!(hydrator.unwrap().context_stems(), [CTX_A]);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_former_replica_of_an_empty_bucket_does_not_serve_before_it_holds_a_claim() {
        let tag = "empty-replica-unclaimed";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        let (store, root) = (local_store(&bucket), StorePath::default());
        prepare_replica(&store, &root, &url_of(tag), &target)
            .await
            .unwrap();
        let record = recorded(&target);
        assert_eq!((record.url, record.hydrated_from), (url_of(tag), None));

        let error = claimed_at_boot(&unwritable_fence(&bucket, 1), &target, tag, false)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("cannot claim"), "{error}");
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_emptied_directory_with_an_older_claim_claims_before_it_serves() {
        let tag = "emptied-older-claim";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        ship_generation_2(&bucket, &writer, tag).await;
        std::fs::remove_file(bucket.join(format!("gen-{:020}/complete", 1))).unwrap();
        let target = scratch(&format!("{tag}-target"));
        claim_generation(1, &bucket, &target, tag, None);
        let store = interrupting_claim(&bucket, 3, unfinish_baseline(&bucket, 2));

        let (hydrator, claimed) = claimed_at_boot(&store, &target, tag, true).await.unwrap();

        assert_eq!(claimed, Some(3));
        assert_eq!(hydrator.unwrap().context_stems(), [CTX_A]);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_served_directory_is_never_emptied_or_shipped_over_another_writer_unasked() {
        for (case, hydrated, landed, older_claim) in [
            ("cache, no claim", true, false, false),
            ("cache, claim landed", true, true, false),
            ("cache with an older claim, no claim", true, false, true),
            ("former replica, claim landed", false, true, false),
        ] {
            let tag = format!("served-{hydrated}-{landed}-{older_claim}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let target = scratch(&format!("{tag}-target"));
            if hydrated {
                let store = unwritable_fence(&bucket, 2);
                let boot = claimed_at_boot(&store, &target, &tag, false);
                assert_eq!(boot.await.unwrap().1, None, "{case}");
                if older_claim {
                    let served = ship::ReplicationRecord {
                        claimed_generation: Some(1),
                        ..recorded(&target)
                    };
                    ship::write_replication_record(&target, &served).unwrap();
                }
                std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"late").unwrap();
                ship_generation_2(&bucket, &writer, &tag).await;
            } else {
                ship::write_replication_record(
                    &target,
                    &ship::ReplicationRecord {
                        url: url_of(&tag),
                        ..ship::ReplicationRecord::of_no_bucket()
                    },
                )
                .unwrap();
            }
            let newest = 1 + u64::from(hydrated) + u64::from(landed);
            if landed {
                cut_off_claim(newest, &bucket, &target, &tag);
            }
            let created = target.join("created-since.ctx");
            std::fs::write(&created, b"local only").unwrap();

            let fenced = claimed_while_serving(&local_store(&bucket), &target, &tag).await;
            assert!(
                matches!(fenced.err(), Some(ship::ShipError::Fenced { .. })),
                "{case}"
            );
            let error = claimed_at_boot(&local_store(&bucket), &target, &tag, false)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("--take-over"), "{case}: {error}");
            assert_eq!(std::fs::read(&created).unwrap(), b"local only", "{case}");
            assert_eq!(newest_fence_in(&bucket), newest, "{case}");

            claimed_at_boot(&local_store(&bucket), &target, &tag, true)
                .await
                .unwrap();
            assert_eq!(created.exists(), !hydrated, "{case}");
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_warm_restart_overtaken_while_it_claims_keeps_its_writes() {
        for claims in [true, false] {
            let tag = format!("warm-overtaken-{claims}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let store = local_store(&bucket);
            let target = scratch(&format!("{tag}-target"));
            let (hydrator, _) = claimed_at_boot(&store, &target, &tag, false).await.unwrap();
            hydrator.unwrap().ensure_context(CTX_A).unwrap();
            let created = target.join("created-since.ctx");
            std::fs::write(&created, b"local only").unwrap();
            ship_generation_2(&bucket, &writer, &tag).await;
            let fence = bucket.join("fence").join(format!("{:020}", 3));
            let overtaken = bucket.join("fence-3");
            std::fs::rename(&fence, &overtaken).unwrap();
            let interrupted = interrupting_claim(&bucket, 3, move || {
                std::fs::rename(overtaken, fence).unwrap();
                match claims {
                    true => Ok(()),
                    false => Err(object_store::Error::NotImplemented {
                        operation: "put".to_string(),
                        implementer: "test".to_string(),
                    }),
                }
            });

            let (_, claimed) = claimed_at_boot(&interrupted, &target, &tag, false)
                .await
                .unwrap();
            assert_eq!(claimed, None);
            claimed_while_serving(&interrupted, &target, &tag)
                .await
                .err()
                .expect("the overtaken writer does not ship");
            for _ in 0..2 {
                let error = claimed_at_boot(&store, &target, &tag, false)
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("--take-over"), "{error}");
            }
            assert_eq!(std::fs::read(&created).unwrap(), b"local only");
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_warm_restart_overtaken_before_it_claims_keeps_its_writes_and_the_new_writers() {
        let tag = "warm-overtaken-early";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        prepared(&bucket, &target, tag).await.unwrap();
        claim_as_recorded(2, &bucket, &target, tag);
        let created = target.join("created-since.ctx");
        std::fs::write(&created, b"local only").unwrap();
        ship_generation_2(&bucket, &writer, tag).await;

        let refused = claimed_while_serving(&local_store(&bucket), &target, tag).await;

        assert!(matches!(
            refused.err(),
            Some(ship::ShipError::Fenced {
                newer_generation: 3
            })
        ));
        assert_eq!(newest_fence_in(&bucket), 3);
        let store = local_store(&bucket);
        let error = claimed_at_boot(&store, &target, tag, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("--take-over"), "{error}");
        prepare_replica(&store, &StorePath::default(), &url_of(tag), &target)
            .await
            .expect_err("a replica would delete the local writes");
        assert_eq!(std::fs::read(&created).unwrap(), b"local only");
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_restart_that_never_reached_the_bucket_is_recorded_as_serving_unclaimed() {
        let tag = "warm-outage";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        prepared(&bucket, &target, tag).await.unwrap();
        claim_as_recorded(2, &bucket, &target, tag);
        let store = unwritable_fence(&bucket, 3);

        claimed_while_serving(&store, &target, tag)
            .await
            .err()
            .expect("the fence cannot be written");
        assert!(recorded(&target).has_served_unclaimed(&url_of(tag)));

        claimed_at_boot(&store, &target, tag, false)
            .await
            .expect("the current writer restarts all the same");
        claimed_while_serving(&local_store(&bucket), &target, tag)
            .await
            .map(drop)
            .unwrap();
        assert_eq!(recorded(&target).pending_claim, None);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn opening_an_empty_directory_after_a_cut_off_boot_does_not_hide_the_bucket() {
        let tag = "offline-empty";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        cut_off_bid(2, &bucket, &target, tag, true);
        drop(AppState::boot(target.clone(), usize::MAX, None).unwrap());

        let (hydrator, claimed) = claimed_at_boot(&local_store(&bucket), &target, tag, false)
            .await
            .unwrap();

        assert_eq!(hydrator.unwrap().context_stems(), [CTX_A]);
        assert_eq!(claimed, Some(3));
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn writes_accepted_without_a_bucket_after_a_cut_off_boot_are_not_dropped() {
        let tag = "offline-after-cut-off";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        prepared(&bucket, &target, tag).await.unwrap();
        std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"late").unwrap();
        ship_generation_2(&bucket, &writer, tag).await;
        cut_off_bid(3, &bucket, &target, tag, true);
        let created = created_without_the_bucket(&target);

        let error = claimed_at_boot(&local_store(&bucket), &target, tag, false)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("--take-over"), "{error}");
        assert!(created.exists());
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_directory_only_read_from_after_a_cut_off_boot_starts_without_a_take_over() {
        let tag = "offline-read-after-cut-off";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        let hydrator = prepared(&bucket, &target, tag).await.unwrap();
        hydrator.ensure_context(CTX_A).unwrap();
        std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"late").unwrap();
        ship_generation_2(&bucket, &writer, tag).await;
        cut_off_bid(3, &bucket, &target, tag, true);
        read_without_the_bucket(&target);

        let (hydrator, claimed) = claimed_at_boot(&local_store(&bucket), &target, tag, false)
            .await
            .unwrap();

        assert!(hydrator.is_some());
        assert_eq!(claimed, Some(4));
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn created_without_the_bucket(target: &FsPath) -> PathBuf {
        let state = AppState::boot(target.to_path_buf(), usize::MAX, None).unwrap();
        let id = state.create("local", Default::default()).unwrap();
        target.join(format!("{id}.ctx"))
    }

    fn read_without_the_bucket(target: &FsPath) {
        let state = AppState::boot(target.to_path_buf(), usize::MAX, None).unwrap();
        assert!(!state.directory().is_empty());
        state.flush_dirty();
        state.persist_usage();
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum FormerRole {
        ReplicaOfAnEmptyBucket,
        Replica,
        Writer,
    }

    async fn directory_of_a_former(
        role: FormerRole,
        tag: &str,
        retired: bool,
    ) -> (PathBuf, PathBuf, PathBuf) {
        let target = scratch(&format!("{tag}-target"));
        let root = StorePath::default();
        if role == FormerRole::ReplicaOfAnEmptyBucket {
            let empty = scratch(&format!("{tag}-empty"));
            prepare_replica(&local_store(&empty), &root, &url_of(tag), &target)
                .await
                .unwrap();
            std::fs::remove_dir_all(empty).unwrap();
        }
        let (bucket, writer) = shipped_bucket(tag, retired).await;
        match role {
            FormerRole::ReplicaOfAnEmptyBucket => {}
            FormerRole::Replica => {
                let store = local_store(&bucket);
                let hydrator = prepare_replica(&store, &root, &url_of(tag), &target)
                    .await
                    .unwrap();
                hydrator.ensure_context(CTX_A).unwrap();
            }
            FormerRole::Writer => {
                let hydrator = prepared(&bucket, &target, tag).await.unwrap();
                hydrator.ensure_context(CTX_A).unwrap();
                claim_as_recorded(2, &bucket, &target, tag);
                std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"late").unwrap();
                ship_generation_2(&bucket, &writer, tag).await;
            }
        }
        (bucket, writer, target)
    }

    const FORMER_ROLES: [FormerRole; 3] = [
        FormerRole::ReplicaOfAnEmptyBucket,
        FormerRole::Replica,
        FormerRole::Writer,
    ];

    #[tokio::test]
    async fn writes_a_former_cache_took_without_the_bucket_are_kept_until_a_take_over() {
        for role in FORMER_ROLES {
            let tag = format!("offline-writes-{role:?}");
            let (bucket, writer, target) = directory_of_a_former(role, &tag, true).await;
            let created = created_without_the_bucket(&target);
            let store = local_store(&bucket);

            let refused = prepare_replica(&store, &StorePath::default(), &url_of(&tag), &target)
                .await
                .expect_err("a replica would delete the writes");
            assert!(refused.to_string().contains("taguru export"), "{refused}");
            let refused = claimed_at_boot(&store, &target, &tag, false)
                .await
                .expect_err("the bucket would replace the writes");
            for advice in ["taguru export", "--take-over"] {
                assert!(refused.to_string().contains(advice), "{refused}");
            }
            assert!(created.exists(), "{role:?}");

            claimed_at_boot(&store, &target, &tag, true)
                .await
                .expect("the operator gave up the local data");
            assert!(!created.exists(), "{role:?}");
            assert!(!recorded(&target).has_served_unclaimed(&url_of(&tag)));
            claimed_at_boot(&store, &target, &tag, false)
                .await
                .expect("nothing is left to ask about");
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_former_cache_only_read_from_without_the_bucket_starts_unasked() {
        for role in FORMER_ROLES {
            let tag = format!("offline-reads-{role:?}");
            let (bucket, writer, target) = directory_of_a_former(role, &tag, true).await;
            if role == FormerRole::ReplicaOfAnEmptyBucket {
                drop(AppState::boot(target.clone(), usize::MAX, None).unwrap());
            } else {
                read_without_the_bucket(&target);
            }
            let store = local_store(&bucket);

            prepare_replica(&store, &StorePath::default(), &url_of(&tag), &target)
                .await
                .expect("a replica deletes no write");
            claimed_at_boot(&store, &target, &tag, false)
                .await
                .expect("the bucket replaces no write");
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_live_writer_does_not_hide_that_a_take_over_drops_local_writes() {
        let tag = "offline-writes-live-writer";
        let role = FormerRole::Replica;
        let (bucket, writer, target) = directory_of_a_former(role, tag, false).await;
        let store = local_store(&bucket);
        let refused = claimed_at_boot(&store, &target, tag, false).await;
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("would depose") && !refused.contains("taguru export"));
        let created = created_without_the_bucket(&target);

        let refused = claimed_at_boot(&store, &target, tag, false).await;

        let refused = refused.unwrap_err().to_string();
        for part in ["would depose", "taguru export", "--take-over"] {
            assert!(refused.contains(part), "{refused}");
        }
        assert!(created.exists());
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn writes_taken_while_another_bucket_did_not_answer_are_kept_until_a_take_over() {
        for bid_was_cut_off in [false, true] {
            let tag = format!("other-bucket-{bid_was_cut_off}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let target = scratch(&format!("{tag}-target"));
            let hydrator = prepared(&bucket, &target, &tag).await.unwrap();
            hydrator.ensure_context(CTX_A).unwrap();
            std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"late").unwrap();
            ship_generation_2(&bucket, &writer, &tag).await;
            if bid_was_cut_off {
                cut_off_bid(3, &bucket, &target, &tag, true);
            }
            let (silent, blocker) = unreachable_store(&format!("{tag}-silent"));
            claimed_at_boot(&silent, &target, "another-bucket", false)
                .await
                .expect("a directory of another bucket is its own truth");
            let created = target.join("created-since.ctx");
            std::fs::write(&created, b"local only").unwrap();

            let refused = claimed_at_boot(&local_store(&bucket), &target, &tag, false)
                .await
                .expect_err("the bucket would replace the writes");

            assert!(refused.to_string().contains("--take-over"), "{refused}");
            assert!(created.exists());
            std::fs::remove_file(blocker).unwrap();
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn writes_taken_without_the_bucket_ship_when_nobody_else_used_it() {
        for claimed_before in [false, true] {
            let tag = format!("offline-writes-unmoved-{claimed_before}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let target = scratch(&format!("{tag}-target"));
            let hydrator = prepared(&bucket, &target, &tag).await.unwrap();
            hydrator.ensure_context(CTX_A).unwrap();
            if claimed_before {
                claim_as_recorded(2, &bucket, &target, &tag);
            }
            let created = created_without_the_bucket(&target);
            let store = local_store(&bucket);

            claimed_at_boot(&store, &target, &tag, false)
                .await
                .expect("the bucket holds nothing this directory has not seen");
            let shipper = claimed_while_serving(&store, &target, &tag).await;

            shipper.map(drop).unwrap();
            assert!(created.exists());
            assert_eq!(recorded(&target).pending_claim, None);
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_boot_that_fails_retires_only_a_generation_it_claimed() {
        let tag = "retire-on-failure";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let store = local_store(&bucket);
        let target = scratch(&format!("{tag}-target"));
        let root = StorePath::default();
        for claimed in [Some(2), None] {
            let boot = prepare_and_claim(&store, &root, &url_of(tag), &target, false).await;
            let to_retire = boot.unwrap().retire_on_failure;
            assert_eq!(to_retire.map(|claim| claim.generation), claimed);
        }
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_generation_claimed_over_unshipped_writes_is_never_retired() {
        for take_over in [false, true] {
            let tag = format!("retire-unshipped-{take_over}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let target = scratch(&format!("{tag}-target"));
            let hydrator = prepared(&bucket, &target, &tag).await.unwrap();
            hydrator.ensure_context(CTX_A).unwrap();
            let created = created_without_the_bucket(&target);
            let (store, root) = (local_store(&bucket), StorePath::default());

            let boot = prepare_and_claim(&store, &root, &url_of(&tag), &target, take_over).await;

            let boot = boot.unwrap();
            let claimed = boot.claimed.map(|claim| claim.generation);
            assert_eq!(claimed, take_over.then_some(2));
            assert_eq!(boot.retire_on_failure, None);
            assert!(created.exists());
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_writer_that_cannot_look_up_its_claim_leaves_the_next_one_to_the_shipper() {
        let tag = "claim-lookup-lost";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        let (hydrator, claimed) = claimed_at_boot(&local_store(&bucket), &target, tag, false)
            .await
            .unwrap();
        assert_eq!(claimed, Some(2));
        hydrator.unwrap().ensure_context(CTX_A).unwrap();
        let record = target.join(ship::REPLICATION_RECORD);
        let before = std::fs::read(&record).unwrap();
        let interruption: Arc<Mutex<Option<Interruption>>> = Arc::default();
        let next = Arc::clone(&interruption);
        *interruption.lock() = Some(Box::new(move || {
            *next.lock() = Some(Box::new(|| {
                Err(object_store::Error::Generic {
                    store: "test",
                    source: "the second lookup failed".into(),
                })
            }));
            Ok(())
        }));
        let store: Arc<dyn ObjectStore> = Arc::new(InterruptedStore {
            inner: local_store(&bucket),
            at: ship::fence_key(&StorePath::default(), 2),
            interruption: Arc::clone(&interruption),
        });

        let (_, claimed) = claimed_at_boot(&store, &target, tag, true).await.unwrap();

        assert!(interruption.lock().is_none(), "the lookup never failed");
        assert_eq!(claimed, None);
        assert_eq!(newest_fence_in(&bucket), 2);
        assert_eq!(std::fs::read(&record).unwrap(), before);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_bucket_that_stops_answering_after_the_claim_does_not_hold_up_the_boot() {
        let tag = "stalled-verification";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        let complete = ship::complete_key(&ship::gen_root(&StorePath::default(), 1));
        let stalled = Arc::new(StalledStore {
            inner: local_store(&bucket),
            at: complete,
            stalled: Arc::default(),
        });
        let stall = Arc::clone(&stalled.stalled);
        let store: Arc<dyn ObjectStore> = Arc::new(InterruptedStore {
            inner: stalled,
            at: ship::fence_key(&StorePath::default(), 2),
            interruption: Arc::new(Mutex::new(Some(Box::new(move || {
                stall.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })))),
        });

        let boot = claimed_at_boot(&store, &target, tag, false);
        let (hydrator, claimed) = tokio::time::timeout(BOOT_CLAIM_PATIENCE * 4, boot)
            .await
            .expect("the boot gives up waiting")
            .unwrap();

        assert!(hydrator.is_some() && claimed.is_none());
        assert!(recorded(&target).has_served_unclaimed(&url_of(tag)));
        assert_eq!(newest_fence_in(&bucket), 2);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_empty_current_writer_restarts_without_the_fence() {
        let tag = "empty-current-writer";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        claim_generation(2, &bucket, &target, tag, None);

        let store = unwritable_fence(&bucket, 3);
        let (_, claimed) = claimed_at_boot(&store, &target, tag, false).await.unwrap();

        assert_eq!(claimed, None);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_bid_kept_from_before_a_rollback_still_finds_its_claim() {
        let tag = "rolled-back-bid";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        let kept = ship::ReplicationRecord {
            pending_claim: Some(ship::PendingClaim {
                url: url_of(tag),
                id: "kept".to_string(),
                first_bid: 8,
                before_serving: true,
            }),
            ..ship::ReplicationRecord::of_no_bucket()
        };
        ship::write_replication_record(&target, &kept).unwrap();
        let (store, root, url) = (local_store(&bucket), StorePath::default(), url_of(tag));

        let (claimed, _) = claim_before_serving(&store, &root, &url, &target, true)
            .await
            .unwrap();
        let record = recorded(&target);
        let landed = ship::landed_claim(&store, &root, &url, &record, claimed);

        assert_eq!(landed.await.unwrap(), Some(2));
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_claim_from_before_a_rollback_proves_nothing_about_a_reused_generation() {
        let tag = "rolled-back-claim";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        prepared(&bucket, &target, tag).await.unwrap();
        let hydrated = recorded(&target);
        ship::write_replication_record(&target, &hydrated.with_claim(&url_of(tag), 3)).unwrap();
        ship_generation_2(&bucket, &writer, tag).await;

        let refused = claimed_while_serving(&local_store(&bucket), &target, tag).await;

        assert!(matches!(
            refused.err(),
            Some(ship::ShipError::Fenced {
                newer_generation: 2
            })
        ));
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_replica_refuses_a_directory_that_served_unclaimed() {
        let tag = "replica-served-unclaimed";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        let store = unwritable_fence(&bucket, 2);
        claimed_at_boot(&store, &target, tag, false).await.unwrap();
        let created = target.join("created-since.ctx");
        std::fs::write(&created, b"local only").unwrap();
        let (unreachable, gone) = unreachable_store("replica-served-unclaimed-gone");

        for store in [local_store(&bucket), unreachable] {
            let error = prepare_replica(&store, &StorePath::default(), &url_of(tag), &target)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("taguru export"), "{error}");
        }

        assert_eq!(std::fs::read(&created).unwrap(), b"local only");
        let _ = std::fs::remove_file(gone);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_replica_refuses_a_writers_directory_until_the_bucket_shows_a_newer_writer() {
        for hydrated_from in [None, Some(1)] {
            let tag = format!("replica-writers-directory-{hydrated_from:?}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let target = scratch(&format!("{tag}-target"));
            prepared(&bucket, &target, &tag).await.unwrap();
            claim_generation(2, &bucket, &target, &tag, hydrated_from);
            let created = target.join("created-since.ctx");
            std::fs::write(&created, b"local only").unwrap();
            let record_file = target.join(ship::REPLICATION_RECORD);
            let record = std::fs::read(&record_file).unwrap();
            let (unreachable, gone) = unreachable_store(&format!("{tag}-gone"));
            let emptied = scratch(&format!("{tag}-emptied"));
            let (rolled_back, other_writer) = shipped_bucket(&format!("{tag}-older"), true).await;

            for (store, reason) in [
                (unreachable, "cannot reach the replication bucket"),
                (local_store(&emptied), "no longer holds that claim"),
                (local_store(&rolled_back), "no longer holds that claim"),
                (local_store(&bucket), "newest writer"),
            ] {
                let error = prepare_replica(&store, &StorePath::default(), &url_of(&tag), &target)
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains(reason), "{error}");
                assert_eq!(std::fs::read(&created).unwrap(), b"local only", "{reason}");
                assert_eq!(std::fs::read(&record_file).unwrap(), record, "{reason}");
            }

            std::fs::write(bucket.join("fence").join(format!("{:020}", 3)), b"{}").unwrap();
            let store = local_store(&bucket);
            prepare_replica(&store, &StorePath::default(), &url_of(&tag), &target)
                .await
                .expect("a former writer's directory becomes a replica");
            assert_eq!(recorded(&target).claimed_generation, None);

            let _ = std::fs::remove_file(gone);
            for dir in [bucket, writer, target, emptied, rolled_back, other_writer] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    async fn recreated_bucket(tag: &str, retire: bool) -> (PathBuf, PathBuf) {
        let writer = scratch(&format!("{tag}-writer"));
        std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"other").unwrap();
        let bucket = ship_ctx_a(tag, &writer, retire).await;
        (bucket, writer)
    }

    #[tokio::test]
    async fn a_hydrated_writer_beside_only_older_claims_keeps_its_data_until_a_take_over() {
        for retired in [true, false] {
            let tag = format!("writer-beside-older-claims-{retired}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let (recreated, other_writer) =
                recreated_bucket(&format!("{tag}-recreated"), retired).await;
            let target = scratch(&format!("{tag}-target"));
            let hydrator = prepared(&bucket, &target, &tag).await.unwrap();
            hydrator.ensure_context(CTX_A).unwrap();
            let claimed = recorded(&target).with_claim(&url_of(&tag), 3);
            ship::write_replication_record(&target, &claimed).unwrap();
            let created = target.join("created-since.ctx");
            std::fs::write(&created, b"local only").unwrap();
            let record_file = target.join(ship::REPLICATION_RECORD);
            let record = std::fs::read(&record_file).unwrap();

            let error = claimed_at_boot(&local_store(&recreated), &target, &tag, false)
                .await
                .expect_err("nobody has taken over from this writer");

            for advice in ["no longer holds that claim", "taguru export", "--take-over"] {
                assert!(error.to_string().contains(advice), "{error}");
            }
            assert_eq!(
                error.to_string().contains("would depose"),
                !retired,
                "{error}"
            );
            assert_eq!(std::fs::read(&created).unwrap(), b"local only");
            assert_eq!(std::fs::read(&record_file).unwrap(), record);

            claimed_at_boot(&local_store(&recreated), &target, &tag, true)
                .await
                .expect("the operator gave up the local data");
            assert!(!created.exists());
            assert_eq!(recorded(&target).claimed_generation, Some(2));

            for dir in [bucket, writer, recreated, other_writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_writer_whose_data_the_bucket_cannot_replace_starts_beside_only_older_claims() {
        let tag = "writer-starts-beside-older-claims";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let (recreated, other_writer) = recreated_bucket(&format!("{tag}-recreated"), true).await;
        let emptied = scratch(&format!("{tag}-emptied"));
        let hydrated = scratch(&format!("{tag}-hydrated"));
        let hydrator = prepared(&bucket, &hydrated, tag).await.unwrap();
        hydrator.ensure_context(CTX_A).unwrap();
        let hydrated_record = recorded(&hydrated).with_claim(&url_of(tag), 3);
        let never_hydrated = scratch(&format!("{tag}-never-hydrated"));
        let own_truth = ship::ReplicationRecord::of_no_bucket().with_claim(&url_of(tag), 3);

        for (store, target, record) in [
            (&bucket, &hydrated, &hydrated_record),
            (&emptied, &hydrated, &hydrated_record),
            (&recreated, &never_hydrated, &own_truth),
        ] {
            ship::write_replication_record(target, record).unwrap();
            let created = target.join("created-since.ctx");
            std::fs::write(&created, b"local only").unwrap();
            claimed_at_boot(&local_store(store), target, tag, false)
                .await
                .expect("no local data is at stake");
            assert_eq!(std::fs::read(&created).unwrap(), b"local only");
        }

        let without_files = scratch(&format!("{tag}-without-files"));
        ship::write_replication_record(&without_files, &hydrated_record).unwrap();
        let (hydrator, _) = claimed_at_boot(&local_store(&recreated), &without_files, tag, false)
            .await
            .expect("an emptied directory holds nothing to lose");
        assert!(hydrator.is_some());

        for dir in [
            bucket,
            writer,
            recreated,
            other_writer,
            emptied,
            hydrated,
            never_hydrated,
            without_files,
        ] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn claimed_by_another_writer(bucket: &FsPath, generation: u64) {
        let fence = bucket.join("fence").join(format!("{generation:020}"));
        std::fs::write(&fence, b"{}").unwrap();
        age(&fence, ship::TAKEOVER_GRACE.as_secs());
    }

    /// A directory filled from `bucket` that then made generation 2 there,
    /// and a write that never shipped.
    async fn writer_of_generation_2(
        bucket: &FsPath,
        tag: &str,
        claims_before_serving: bool,
    ) -> (PathBuf, PathBuf) {
        let store = local_store(bucket);
        let target = scratch(&format!("{tag}-target"));
        let hydrator = match claims_before_serving {
            true => {
                let (hydrator, claimed) =
                    claimed_at_boot(&store, &target, tag, false).await.unwrap();
                assert_eq!(claimed, Some(2));
                hydrator
            }
            false => {
                let hydrator = prepared(bucket, &target, tag).await;
                drop(claimed_while_serving(&store, &target, tag).await.unwrap());
                hydrator
            }
        };
        hydrator.unwrap().ensure_context(CTX_A).unwrap();
        assert_eq!(recorded(&target).claimed_generation, Some(2));
        let created = target.join("created-since.ctx");
        std::fs::write(&created, b"local only").unwrap();
        (target, created)
    }

    #[tokio::test]
    async fn a_writer_whose_number_another_writer_reached_keeps_its_data_until_a_take_over() {
        for claims_before_serving in [true, false] {
            for newest in [2, 3] {
                let tag = format!("number-reached-{newest}-{claims_before_serving}");
                let (bucket, writer) = shipped_bucket(&tag, true).await;
                let (target, created) =
                    writer_of_generation_2(&bucket, &tag, claims_before_serving).await;
                let (recreated, other_writer) =
                    recreated_bucket(&format!("{tag}-recreated"), true).await;
                for _ in 1..newest {
                    ship_generation_2(&recreated, &other_writer, &tag).await;
                }
                let store = local_store(&recreated);
                let record_file = target.join(ship::REPLICATION_RECORD);
                let record = std::fs::read(&record_file).unwrap();

                let as_writer = claimed_at_boot(&store, &target, &tag, false)
                    .await
                    .expect_err("the bucket holds another writer's data");
                let as_replica =
                    prepare_replica(&store, &StorePath::default(), &url_of(&tag), &target)
                        .await
                        .expect_err("the bucket holds another writer's data");

                for error in [&as_writer, &as_replica] {
                    let error = error.to_string();
                    assert!(error.contains("no longer holds that claim"), "{error}");
                    assert!(error.contains("taguru export"), "{error}");
                }
                assert!(as_writer.to_string().contains("--take-over"), "{as_writer}");
                assert_eq!(std::fs::read(&created).unwrap(), b"local only");
                assert_eq!(std::fs::read(&record_file).unwrap(), record);
                assert_eq!(newest_fence_in(&recreated), newest);

                let (hydrator, claimed) = claimed_at_boot(&store, &target, &tag, true)
                    .await
                    .expect("the operator gave up the local data");
                assert_eq!(hydrator.unwrap().context_stems(), [CTX_A, CTX_B]);
                assert_eq!(claimed, Some(newest + 1));
                assert!(!created.exists());

                for dir in [bucket, writer, recreated, other_writer, target] {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
    }

    #[tokio::test]
    async fn a_writer_whose_claim_object_was_deleted_is_refused_beside_a_newer_claim() {
        let tag = "claim-object-deleted";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let (target, created) = writer_of_generation_2(&bucket, tag, true).await;
        ship_generation_2(&bucket, &writer, tag).await;
        std::fs::remove_file(bucket.join("fence").join(format!("{:020}", 2))).unwrap();

        let error = try_prepared(&bucket, &target, tag).await.unwrap_err();

        assert!(error.to_string().contains("under fence/"), "{error}");
        assert_eq!(std::fs::read(&created).unwrap(), b"local only");
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_writer_whose_claim_the_bucket_still_holds_starts_as_before() {
        for deposed in [false, true] {
            let tag = format!("claim-still-held-{deposed}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let (target, created) = writer_of_generation_2(&bucket, &tag, true).await;
            if deposed {
                ship_generation_2(&bucket, &writer, &tag).await;
            }

            claimed_at_boot(&local_store(&bucket), &target, &tag, false)
                .await
                .expect("the bucket holds this directory's claim");

            assert_eq!(created.exists(), !deposed);
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_claim_recorded_without_its_id_is_judged_by_its_number() {
        for newest in [2, 3] {
            let tag = format!("claim-without-id-{newest}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let (target, created) = writer_of_generation_2(&bucket, &tag, true).await;
            let record_file = target.join(ship::REPLICATION_RECORD);
            let mut record: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&record_file).unwrap()).unwrap();
            assert!(record["claim_id"].is_string(), "{record}");
            record.as_object_mut().unwrap().remove("claim_id");
            std::fs::write(&record_file, record.to_string()).unwrap();
            let (recreated, other_writer) =
                recreated_bucket(&format!("{tag}-recreated"), true).await;
            for _ in 1..newest {
                ship_generation_2(&recreated, &other_writer, &tag).await;
            }

            claimed_at_boot(&local_store(&recreated), &target, &tag, false)
                .await
                .expect("nothing says whose claim it was");

            let is_taken_for_the_newest_writer = newest == 2;
            assert_eq!(created.exists(), is_taken_for_the_newest_writer);
            for dir in [bucket, writer, recreated, other_writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_writer_whose_data_the_bucket_cannot_replace_starts_although_its_claim_is_lost() {
        for newest_generation_is_what_it_hydrated in [true, false] {
            let tag = format!("lost-claim-starts-{newest_generation_is_what_it_hydrated}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let (target, created) = writer_of_generation_2(&bucket, &tag, true).await;
            claimed_by_another_writer(&bucket, 2);
            claimed_by_another_writer(&bucket, 3);
            if !newest_generation_is_what_it_hydrated {
                drop(unfinish_baseline(&bucket, 1));
            }

            claimed_at_boot(&local_store(&bucket), &target, &tag, false)
                .await
                .expect("the bucket has nothing to put in place of the local data");

            assert_eq!(std::fs::read(&created).unwrap(), b"local only");
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_never_hydrated_writer_does_not_replace_the_data_of_one_that_reached_its_number() {
        let tag = "own-truth-number-reached";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let (recreated, other_writer) = recreated_bucket(&format!("{tag}-recreated"), true).await;
        let store = local_store(&recreated);

        let error = claimed_at_boot(&store, &writer, tag, false)
            .await
            .expect_err("the bucket holds another writer's data");

        assert!(error.to_string().contains("--take-over"), "{error}");
        assert_eq!(newest_fence_in(&recreated), 1);

        let (hydrator, _) = claimed_at_boot(&store, &writer, tag, true).await.unwrap();
        assert!(hydrator.is_none(), "its own data stays the truth");

        for file in std::fs::read_dir(&writer).unwrap() {
            let file = file.unwrap();
            if file.file_name() != ship::REPLICATION_RECORD {
                std::fs::remove_file(file.path()).unwrap();
            }
        }
        let (hydrator, claimed) = claimed_at_boot(&store, &writer, tag, false)
            .await
            .expect("an emptied directory holds nothing to lose");
        assert!(hydrator.is_some());
        assert_eq!(claimed, Some(2));

        for dir in [bucket, writer, recreated, other_writer] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_emptied_directory_whose_claim_is_lost_claims_before_it_serves() {
        for hydrated_from in [Some(1), None] {
            let tag = format!("emptied-claim-lost-{hydrated_from:?}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let (target, _) = writer_of_generation_2(&bucket, &tag, true).await;
            let record = ship::ReplicationRecord {
                hydrated_from,
                ..recorded(&target)
            };
            std::fs::remove_dir_all(&target).unwrap();
            std::fs::create_dir(&target).unwrap();
            ship::write_replication_record(&target, &record).unwrap();
            claimed_by_another_writer(&bucket, 2);
            drop(unfinish_baseline(&bucket, 1));

            let (_, claimed) = claimed_at_boot(&local_store(&bucket), &target, &tag, false)
                .await
                .unwrap();

            assert_eq!(claimed, Some(3));
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_claim_after_a_lost_one_does_not_count_the_lost_number_as_its_own() {
        for claims_before_serving in [true, false] {
            let tag = format!("claims-since-lost-{claims_before_serving}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let (target, _) = writer_of_generation_2(&bucket, &tag, true).await;
            claimed_by_another_writer(&bucket, 2);
            let store = local_store(&bucket);

            match claims_before_serving {
                true => drop(claimed_at_boot(&store, &target, &tag, true).await.unwrap()),
                false => drop(claimed_while_serving(&store, &target, &tag).await.unwrap()),
            }

            let record = recorded(&target);
            assert_eq!(record.claimed_generation, Some(3));
            assert_eq!(record.claims_since, Some(3));
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_boot_claim_overtaken_before_the_second_hydration_keeps_its_id() {
        let tag = "overtaken-boot-claim";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        ship_generation_2(&bucket, &writer, tag).await;
        let finish_baseline = unfinish_baseline(&bucket, 2);
        let overtaken = bucket.clone();
        let store = interrupting_claim(&bucket, 3, move || {
            claimed_by_another_writer(&overtaken, 4);
            finish_baseline()
        });
        let target = scratch(&format!("{tag}-target"));

        let (_, claimed) = claimed_at_boot(&store, &target, tag, true).await.unwrap();

        assert_eq!(claimed, Some(3));
        let record = recorded(&target);
        assert_eq!(record.hydrated_from, Some(2));
        assert!(record.claim_id.is_some());
        let lost = ship::recorded_claim_is_lost(&store, &StorePath::default(), &record).await;
        assert!(!lost.unwrap());
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_higher_hydrated_number_does_not_vouch_after_the_claim_is_lost() {
        let tag = "higher-hydrated-number";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        ship_generation_2(&bucket, &writer, tag).await;
        let target = scratch(&format!("{tag}-target"));
        claimed_at_boot(&local_store(&bucket), &target, tag, false)
            .await
            .unwrap();
        assert_eq!(recorded(&target).claimed_generation, Some(3));
        assert_eq!(recorded(&target).hydrated_from, Some(2));
        let (recreated, other_writer) = recreated_bucket(&format!("{tag}-recreated"), true).await;

        let refused = claimed_while_serving(&local_store(&recreated), &target, tag).await;

        assert!(matches!(
            refused.err(),
            Some(ship::ShipError::Fenced {
                newer_generation: 1
            })
        ));
        for dir in [bucket, writer, recreated, other_writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_unreadable_claim_stops_only_a_start_that_depends_on_the_bucket() {
        let tag = "claim-unreadable";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let (target, created) = writer_of_generation_2(&bucket, tag, true).await;
        let own_truth = scratch(&format!("{tag}-own-truth"));
        std::fs::write(own_truth.join("created-since.ctx"), b"local only").unwrap();
        let record = ship::ReplicationRecord {
            hydrated_from: None,
            ..recorded(&target)
        };
        ship::write_replication_record(&own_truth, &record).unwrap();
        let unreadable = || {
            interrupting_claim(&bucket, 2, || {
                Err(object_store::Error::Generic {
                    store: "test",
                    source: "outage".into(),
                })
            })
        };

        let error = claimed_at_boot(&unreadable(), &target, tag, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("still holds"), "{error}");
        assert_eq!(std::fs::read(&created).unwrap(), b"local only");
        claimed_at_boot(&unreadable(), &own_truth, tag, false)
            .await
            .expect("local disk is its truth");

        for dir in [bucket, writer, target, own_truth] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_claim_made_while_serving_does_not_displace_a_writer_that_reached_its_number() {
        let tag = "number-reached-while-serving";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let (target, _) = writer_of_generation_2(&bucket, tag, true).await;
        let (recreated, other_writer) = recreated_bucket(&format!("{tag}-recreated"), true).await;
        ship_generation_2(&recreated, &other_writer, tag).await;

        let refused = claimed_while_serving(&local_store(&recreated), &target, tag).await;

        assert!(matches!(
            refused.err(),
            Some(ship::ShipError::Fenced {
                newer_generation: 2
            })
        ));
        assert_eq!(newest_fence_in(&recreated), 2);
        for dir in [bucket, writer, recreated, other_writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_replica_starts_on_a_former_writers_emptied_directory_beside_an_empty_bucket() {
        let tag = "replica-emptied-directory";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        std::fs::create_dir_all(bucket.join("fence")).unwrap();
        claim_generation(1, &bucket, &target, tag, None);
        std::fs::remove_dir_all(bucket.join("fence")).unwrap();

        let store = local_store(&bucket);
        prepare_replica(&store, &StorePath::default(), &url_of(tag), &target)
            .await
            .expect("an emptied directory holds nothing to lose");

        assert_eq!(recorded(&target).claimed_generation, None);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_recovered_claim_already_overtaken_does_not_hide_what_was_served() {
        let tag = "recovered-overtaken";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        prepared(&bucket, &target, tag).await.unwrap();
        cut_off_claim(2, &bucket, &target, tag);
        let created = target.join("created-since.ctx");
        std::fs::write(&created, b"local only").unwrap();
        ship_generation_2(&bucket, &writer, tag).await;

        let refused = claimed_while_serving(&local_store(&bucket), &target, tag).await;

        assert!(matches!(
            refused.err(),
            Some(ship::ShipError::Fenced {
                newer_generation: 3
            })
        ));
        assert!(recorded(&target).has_served_unclaimed(&url_of(tag)));
        claimed_at_boot(&local_store(&bucket), &target, tag, false)
            .await
            .unwrap_err();
        assert_eq!(std::fs::read(&created).unwrap(), b"local only");
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_directory_filled_after_a_refused_empty_start_is_its_own_truth() {
        let tag = "filled-after-refusal";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let finish_baseline = unfinish_baseline(&bucket, 1);
        let target = scratch(&format!("{tag}-target"));
        claimed_at_boot(&unwritable_fence(&bucket, 2), &target, tag, true)
            .await
            .unwrap_err();
        std::fs::write(target.join("restored.ctx"), b"local only").unwrap();
        finish_baseline().unwrap();

        let store = local_store(&bucket);
        let (hydrator, claimed) = claimed_at_boot(&store, &target, tag, false).await.unwrap();
        assert!(hydrator.is_none() && claimed.is_none());
        assert!(claimed_while_serving(&store, &target, tag).await.is_ok());
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn writes_served_beside_another_bucket_are_not_dropped_on_the_way_back() {
        let tag = "served-beside-another-bucket";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        prepared(&bucket, &target, tag).await.unwrap();
        let record = recorded(&target);
        ship::write_replication_record(
            &target,
            &ship::ReplicationRecord {
                pending_claim: Some(ship::PendingClaim {
                    url: url_of("elsewhere"),
                    id: "elsewhere".to_string(),
                    first_bid: 1,
                    before_serving: false,
                }),
                ..record
            },
        )
        .unwrap();
        let created = target.join("created-since.ctx");
        std::fs::write(&created, b"local only").unwrap();
        ship_generation_2(&bucket, &writer, tag).await;

        let error = claimed_at_boot(&local_store(&bucket), &target, tag, false)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("--take-over"), "{error}");
        assert_eq!(std::fs::read(&created).unwrap(), b"local only");
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_current_writer_recorded_by_the_last_release_restarts_without_the_fence() {
        let tag = "last-release";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        let hydrator = prepared(&bucket, &target, tag).await.unwrap();
        hydrator.ensure_context(CTX_A).unwrap();
        claim_generation(2, &bucket, &target, tag, Some(1));

        let store = unwritable_fence(&bucket, 3);
        let (_, claimed) = claimed_at_boot(&store, &target, tag, false).await.unwrap();

        assert_eq!(claimed, None);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_taken_over_former_replica_ships_its_own_data() {
        let tag = "served-take-over";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        ship::write_replication_record(
            &target,
            &ship::ReplicationRecord {
                url: url_of(tag),
                ..ship::ReplicationRecord::of_no_bucket()
            },
        )
        .unwrap();
        cut_off_claim(2, &bucket, &target, tag);
        std::fs::write(target.join("created-since.ctx"), b"local only").unwrap();

        let store = local_store(&bucket);
        let (hydrator, claimed) = claimed_at_boot(&store, &target, tag, true).await.unwrap();
        assert!(hydrator.is_none() && claimed.is_none());
        let shipper = claimed_while_serving(&store, &target, tag).await;

        assert!(shipper.is_ok());
        assert_eq!(recorded(&target).claimed_generation, Some(3));
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_outage_after_the_second_hydration_leaves_a_cache_that_a_take_over_hydrates() {
        let tag = "outage-after-claim";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let sidecar = published_key(&bucket, 1, &format!("{CTX_A}.meta.json"));
        let outage: Arc<Mutex<Option<Interruption>>> = Arc::default();
        let armed = Arc::clone(&outage);
        let second_hydration = InterruptedStore {
            inner: interrupting_claim(&bucket, 2, unfinish_baseline(&bucket, 1)),
            at: sidecar,
            interruption: Arc::new(Mutex::new(Some(Box::new(move || {
                *armed.lock() = Some(Box::new(|| {
                    Err(object_store::Error::Generic {
                        store: "test",
                        source: "outage".into(),
                    })
                }));
                Ok(())
            })))),
        };
        let store: Arc<dyn ObjectStore> = Arc::new(InterruptedStore {
            inner: Arc::new(second_hydration),
            at: ship::complete_key(&ship::gen_root(&StorePath::default(), 1)),
            interruption: outage,
        });
        let target = scratch(&format!("{tag}-target"));
        let _ = claimed_at_boot(&store, &target, tag, true).await;
        assert_eq!(recorded(&target).claimed_generation, None);
        assert_eq!(recorded(&target).hydrated_from, Some(1));

        std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"late").unwrap();
        ship_generation_2(&bucket, &writer, tag).await;
        let refused = claimed_while_serving(&local_store(&bucket), &target, tag).await;
        assert!(refused.is_err());

        assert_eq!(recorded(&target).hydrated_from, Some(1));

        let store = local_store(&bucket);
        let error = claimed_at_boot(&store, &target, tag, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("--take-over"), "{error}");
        let (hydrator, claimed) = claimed_at_boot(&store, &target, tag, true).await.unwrap();
        assert_eq!(hydrator.unwrap().context_stems(), [CTX_A, CTX_B]);
        assert_eq!(claimed, Some(4));
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_replica_refuses_data_that_was_never_shipped() {
        let tag = "replica-unshipped";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let finish_baseline = unfinish_baseline(&bucket, 1);
        let target = scratch(&format!("{tag}-target"));
        let _ = claimed_at_boot(&unwritable_fence(&bucket, 2), &target, tag, true).await;
        let created = target.join("created-since.ctx");
        std::fs::write(&created, b"local only").unwrap();
        finish_baseline().unwrap();
        let _ = claimed_while_serving(&local_store(&bucket), &target, tag).await;

        let (store, root) = (local_store(&bucket), StorePath::default());
        prepare_replica(&store, &root, &url_of(tag), &target)
            .await
            .unwrap_err();

        assert_eq!(std::fs::read(&created).unwrap(), b"local only");
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_directory_hydrated_past_its_own_claim_can_claim_again() {
        let tag = "displaced-by-a-third";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        ship_generation_2(&bucket, &writer, tag).await;
        ship_generation_2(&bucket, &writer, tag).await;
        let target = scratch(&format!("{tag}-target"));
        prepared(&bucket, &target, tag).await.unwrap();
        let hydrated = recorded(&target);
        ship::write_replication_record(&target, &hydrated.with_claim(&url_of(tag), 2)).unwrap();

        let shipper = claimed_while_serving(&local_store(&bucket), &target, tag)
            .await
            .unwrap();
        drop(shipper);
        assert_eq!(newest_fence_in(&bucket), 4);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_directory_in_use_is_neither_changed_nor_claimed() {
        let tag = "claims-locked";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        let lock = crate::storage::lock_data_dir(&target).unwrap();

        claimed_at_boot(&local_store(&bucket), &target, tag, false)
            .await
            .unwrap_err();

        assert_eq!(newest_fence_in(&bucket), 1);
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
        drop(lock);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_replica_start_changes_nothing_in_a_directory_in_use() {
        let tag = "replica-locked";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        let lock = crate::storage::lock_data_dir(&target).unwrap();

        let refused = replica_at_boot(&local_store(&bucket), &target, tag).await;

        let refusal = refused.unwrap_err().to_string();
        assert!(
            refusal.contains("held by another taguru process"),
            "{refusal}"
        );
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
        drop(lock);
        let (hydrator, _lock) = replica_at_boot(&local_store(&bucket), &target, tag)
            .await
            .unwrap();
        assert_eq!(hydrator.context_stems(), [CTX_A]);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_refused_replica_start_removes_nothing_from_the_directory() {
        let tag = "replica-refused-keeps-files";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        let staged = target.join(".taguru.tmp1-1");
        std::fs::write(&staged, b"").unwrap();
        std::fs::write(target.join("foreign.ctx"), b"not a cache").unwrap();

        replica_at_boot(&local_store(&bucket), &target, tag)
            .await
            .unwrap_err();

        assert!(staged.exists());
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_start_creates_a_data_directory_that_does_not_exist() {
        let tag = "start-creates-directory";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let store = local_store(&bucket);
        let parent = scratch(&format!("{tag}-parent"));

        let (hydrator, _lock) = replica_at_boot(&store, &parent.join("replica"), tag)
            .await
            .unwrap();
        assert_eq!(hydrator.context_stems(), [CTX_A]);

        let (hydrator, claimed) = claimed_at_boot(&store, &parent.join("writer"), tag, false)
            .await
            .unwrap();
        assert_eq!(hydrator.unwrap().context_stems(), [CTX_A]);
        assert_eq!(claimed, Some(2));
        for dir in [bucket, writer, parent] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_claim_made_while_serving_never_displaces_what_another_writer_shipped() {
        for shipped_during_the_claim in [false, true] {
            let tag = format!("displaced-late-{shipped_during_the_claim}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let target = scratch(&format!("{tag}-target"));
            let unwritable = interrupting_claim(&bucket, 2, || {
                Err(object_store::Error::NotImplemented {
                    operation: "put".to_string(),
                    implementer: "test".to_string(),
                })
            });
            let (hydrator, claimed) = claimed_at_boot(&unwritable, &target, &tag, false)
                .await
                .expect("a fence that cannot be written does not stop the boot");
            assert!(hydrator.is_some() && claimed.is_none());
            assert_eq!(recorded(&target).claimed_generation, None);

            std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"late").unwrap();
            ship_generation_2(&bucket, &writer, &tag).await;
            let store = match shipped_during_the_claim {
                true => interrupting_claim(&bucket, 3, unfinish_baseline(&bucket, 2)),
                false => local_store(&bucket),
            };
            let refused = claimed_while_serving(&store, &target, &tag).await.err();
            assert!(matches!(
                refused,
                Some(ship::ShipError::Fenced {
                    newer_generation: 2
                })
            ));
            let made_a_claim = shipped_during_the_claim;
            assert_eq!(newest_fence_in(&bucket), 2 + u64::from(made_a_claim));
            let again = claimed_while_serving(&store, &target, &tag).await.err();
            assert!(matches!(again, Some(ship::ShipError::Fenced { .. })));

            let error = try_prepared(&bucket, &target, &tag).await.unwrap_err();
            assert!(error.to_string().contains("--take-over"), "{error}");
            let store = local_store(&bucket);
            let (hydrator, _) = claimed_at_boot(&store, &target, &tag, true).await.unwrap();
            assert_eq!(hydrator.unwrap().context_stems(), [CTX_A, CTX_B]);
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_hydrated_writer_does_not_claim_past_a_newer_complete_generation() {
        for (claimed, refused) in [(1, true), (2, false)] {
            let tag = format!("displaced-warm-{claimed}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            ship_generation_2(&bucket, &writer, &tag).await;
            let target = scratch(&format!("{tag}-target"));
            claim_generation(claimed, &bucket, &target, &tag, Some(1));

            let claim = claimed_while_serving(&local_store(&bucket), &target, &tag).await;

            assert_eq!(claim.is_err(), refused, "claimed {claimed}");
            assert_eq!(newest_fence_in(&bucket), 3 - u64::from(refused));
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn ship_generation_3_over(bucket: &FsPath) {
        let generation = |n: u64| bucket.join(format!("gen-{n:020}"));
        std::fs::rename(generation(2), generation(3)).unwrap();
        std::fs::write(bucket.join("fence").join(format!("{:020}", 3)), b"{}").unwrap();
    }

    #[tokio::test]
    async fn a_claim_that_cannot_be_looked_up_refuses_the_boot() {
        let tag = "cut-off-unreadable";
        let (bucket, _writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        prepared(&bucket, &target, tag).await.unwrap();
        cut_off_claim(2, &bucket, &target, tag);
        let store: Arc<dyn ObjectStore> = Arc::new(AlwaysFailsGetStore {
            inner: local_store(&bucket),
            attempts: Arc::default(),
        });
        let (root, url) = (StorePath::default(), url_of(tag));

        let writer = prepare(&store, &root, &url, &target, true).await;
        let replica = prepare_replica(&store, &root, &url, &target).await;
        for error in [writer.unwrap_err(), replica.unwrap_err()] {
            assert!(error.to_string().contains("newest claim"), "{error}");
        }
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_unclaimed_directory_is_verified_again_once_the_lineage_moved() {
        for same_generation in [true, false] {
            let tag = format!("unclaimed-moved-{same_generation}");
            let (bucket, writer) = shipped_bucket(&tag, true).await;
            let target = scratch(&format!("{tag}-target"));
            prepared(&bucket, &target, &tag).await.unwrap();
            let created = target.join("created-since.ctx");
            std::fs::write(&created, b"local only").unwrap();
            if same_generation {
                edit_manifest(&bucket, 1, |manifest| {
                    manifest.lanes.clear();
                });
            } else {
                ship_generation_2(&bucket, &writer, &tag).await;
            }

            let hydrator = prepared(&bucket, &target, &tag).await.unwrap();
            assert_eq!(hydrator.generation(), Some(1 + u64::from(!same_generation)));
            assert!(!created.exists(), "same generation: {same_generation}");
            for dir in [bucket, writer, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn an_emptied_unclaimed_directory_hydrates_again_even_after_a_cut_off_attempt() {
        let tag = "unclaimed-emptied";
        let (bucket, _writer) = shipped_bucket(tag, true).await;
        let landed_first = "0.group";
        edit_manifest(&bucket, 1, |manifest| {
            let entry = ManifestFile::of(b"{}");
            manifest.files.insert(landed_first.to_string(), entry);
        });
        std::fs::write(
            bucket.join(format!("gen-{:020}/files/{landed_first}", 1)),
            b"{}",
        )
        .unwrap();
        let target = scratch("unclaimed-emptied-target");
        prepared(&bucket, &target, tag).await.unwrap();
        for entry in std::fs::read_dir(&target).unwrap() {
            let path = entry.unwrap().path();
            if !path.ends_with(ship::REPLICATION_RECORD) {
                std::fs::remove_file(path).unwrap();
            }
        }
        std::fs::write(target.join(".taguru.lock"), b"").unwrap();
        std::fs::write(target.join(".taguru.tmp1-1"), b"").unwrap();
        std::fs::create_dir(target.join("lost+found")).unwrap();

        prepare(
            &failing_sidecar(&bucket),
            &StorePath::default(),
            &url_of(tag),
            &target,
            false,
        )
        .await
        .unwrap_err();
        assert!(target.join(landed_first).exists());

        let hydrator = prepared(&bucket, &target, tag).await.unwrap();
        assert_eq!(hydrator.context_stems(), [CTX_A]);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn failing_sidecar(bucket: &FsPath) -> Arc<dyn ObjectStore> {
        Arc::new(PermanentGetFailStore {
            inner: local_store(bucket),
            fails_on: published_key(bucket, 1, &format!("{CTX_A}.meta.json")),
            attempts: Arc::default(),
        })
    }

    #[tokio::test]
    async fn a_cut_off_hydration_is_not_trusted_when_the_bucket_returns_to_the_former_manifest() {
        let tag = "unclaimed-returned";
        let (bucket, _writer) = shipped_bucket(tag, true).await;
        let target = scratch("unclaimed-returned-target");
        prepared(&bucket, &target, tag).await.unwrap();
        std::fs::write(target.join(format!("{CTX_A}.meta.json")), b"patched").unwrap();
        let complete = bucket.join(format!("gen-{:020}/complete", 1));
        let former = std::fs::read(&complete).unwrap();
        edit_manifest(&bucket, 1, |manifest| manifest.lanes.clear());
        prepare(
            &failing_sidecar(&bucket),
            &StorePath::default(),
            &url_of(tag),
            &target,
            false,
        )
        .await
        .unwrap_err();
        std::fs::write(&complete, former).unwrap();

        let hydrator = prepared(&bucket, &target, tag).await.unwrap();
        assert_eq!(hydrator.context_stems(), [CTX_A]);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_directory_that_served_as_a_replica_in_an_outage_is_verified_again() {
        let tag = "unclaimed-degraded";
        let (bucket, _writer) = shipped_bucket(tag, true).await;
        let target = scratch("unclaimed-degraded-target");
        prepared(&bucket, &target, tag).await.unwrap();
        let changed = target.join("0.group");
        let (unreachable, gone) = unreachable_store("unclaimed-degraded-gone");
        prepare_replica(&unreachable, &StorePath::default(), &url_of(tag), &target)
            .await
            .expect("a cache boots degraded");
        std::fs::write(&changed, b"reconciled by the replica").unwrap();

        prepared(&bucket, &target, tag).await.unwrap();
        assert!(!changed.exists());
        let _ = std::fs::remove_file(&gone);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_replica_conversion_cut_off_midway_is_not_taken_for_the_writers_own_work() {
        let tag = "unclaimed-converted";
        let (bucket, _writer) = shipped_bucket(tag, true).await;
        let target = scratch("unclaimed-converted-target");
        let first = prepared(&bucket, &target, tag).await.unwrap();
        first.ensure_context(CTX_A).unwrap();
        std::fs::write(target.join(format!("{CTX_A}.meta.json")), b"patched").unwrap();
        prepare_replica(
            &failing_sidecar(&bucket),
            &StorePath::default(),
            &url_of(tag),
            &target,
        )
        .await
        .unwrap_err();

        let hydrator = prepared(&bucket, &target, tag)
            .await
            .expect("a half-converted directory is verified against the bucket");
        assert_eq!(hydrator.context_stems(), [CTX_A]);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn owed_families_are_none_without_a_directory_and_unknown_when_it_cannot_be_read() {
        let dir = scratch("owed-unreadable");
        assert!(hydrating_stems(&dir.join("absent")).unwrap().is_empty());
        let file = dir.join("not-a-directory");
        std::fs::write(&file, b"").unwrap();
        hydrating_stems(&file).expect_err("unknown must not pass for none");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_restart_fetches_only_the_families_still_owed() {
        let (bucket, writer) = shipped_bucket("resume-partial", true).await;
        const CTX_B: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"image-b").unwrap();
        std::fs::write(
            writer.join(format!("{CTX_B}.meta.json")),
            meta_json(CTX_B, "ctx_b", "d"),
        )
        .unwrap();
        ship_generation_2(&bucket, &writer, "resume-partial").await;

        let target = scratch("resume-partial-target");
        let first = prepared(&bucket, &target, "resume-partial").await.unwrap();
        first.ensure_context(CTX_A).unwrap();
        std::fs::write(target.join(format!("{CTX_A}.ctx")), b"flushed since").unwrap();
        claim_generation(3, &bucket, &target, "resume-partial", Some(2));

        let resumed = prepared(&bucket, &target, "resume-partial").await.unwrap();
        assert_eq!(resumed.context_stems(), [CTX_B.to_string()]);
        resumed.ensure_context(CTX_A).unwrap();
        assert_eq!(
            std::fs::read(target.join(format!("{CTX_A}.ctx"))).unwrap(),
            b"flushed since",
            "a family that landed before the restart belongs to this writer"
        );
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_family_deleted_before_it_landed_stays_deleted_across_a_restart() {
        let (bucket, _writer) = shipped_bucket("resume-veto", true).await;
        let target = scratch("resume-veto-target");
        let first = prepared(&bucket, &target, "resume-veto").await.unwrap();
        claim_generation(2, &bucket, &target, "resume-veto", Some(1));
        first.veto(CTX_A).unwrap();
        assert!(prepared(&bucket, &target, "resume-veto").await.is_none());
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_marker_that_cannot_be_cleared_leaves_the_family_unsettled() {
        let (bucket, _writer) = shipped_bucket("resume-stuck", true).await;
        let target = scratch("resume-stuck-target");
        let hydrator = prepared(&bucket, &target, "resume-stuck").await.unwrap();
        let marker = hydrating_marker_path(&target, CTX_A);
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();

        hydrator.ensure_context(CTX_A).unwrap_err();
        assert!(!hydrator.is_settled(CTX_A));

        let deletion = target.join(format!("{CTX_A}.deleted"));
        let state = boot_hydrating(&target, hydrator).unwrap();
        assert!(matches!(state.delete(CTX_A), Some(Err(_))));
        assert!(deletion.exists(), "the deletion must resume at boot");
        drop(state);

        claim_generation(2, &bucket, &target, "resume-stuck", Some(1));
        let resumed = prepared(&bucket, &target, "resume-stuck").await.unwrap();
        let state = boot_hydrating(&target, resumed).unwrap();
        assert!(!state.context_id_exists(CTX_A));
        assert!(deletion.exists(), "still unfinished, so still marked");

        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    async fn ship_generation_2(bucket: &FsPath, writer: &FsPath, tag: &str) {
        let mut shipper = Shipper::claim(
            local_store(bucket),
            StorePath::default(),
            url_of(tag),
            writer.to_path_buf(),
            Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
            AppState::boot(scratch(&format!("{tag}-state")), usize::MAX, None).unwrap(),
            None,
            true,
        )
        .await
        .unwrap();
        shipper.cycle().await.unwrap();
        shipper.retire_generation().await;
    }

    #[tokio::test]
    async fn a_family_cut_off_before_its_schema_landed_resumes_at_the_next_boot() {
        let (bucket, writer) = shipped_bucket("resume-schema", true).await;
        let schema = format!("{CTX_A}.schema.json");
        std::fs::write(writer.join(&schema), b"{}").unwrap();
        std::fs::write(
            writer.join(format!("{CTX_A}.meta.json")),
            format!(
                r#"{{"id":"{CTX_A}","name":"ctx_a","schema_digest":"{}"}}"#,
                crate::sha256::sha256_hex(b"{}")
            ),
        )
        .unwrap();
        ship_generation_2(&bucket, &writer, "resume-schema").await;
        let target = scratch("resume-schema-target");
        prepared(&bucket, &target, "resume-schema").await.unwrap();
        claim_generation(3, &bucket, &target, "resume-schema", Some(2));
        std::fs::write(target.join(format!("{CTX_A}.ctx")), b"image-v1").unwrap();

        let resumed = prepared(&bucket, &target, "resume-schema").await.unwrap();
        let state = boot_hydrating(&target, Arc::clone(&resumed)).unwrap();
        assert!(state.context_id_exists(CTX_A));
        resumed.ensure_context(CTX_A).unwrap();
        assert_eq!(std::fs::read(target.join(schema)).unwrap(), b"{}");
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_unfinished_import_stays_reported_while_its_context_is_pending() {
        let (bucket, _writer) = shipped_bucket("pending-import", true).await;
        let target = scratch("pending-import-target");
        let hydrator = prepared(&bucket, &target, "pending-import").await.unwrap();
        let marker = crate::registry::import_marker_path(&target, CTX_A, "doc-1");
        std::fs::write(
            &marker,
            format!(r#"{{"context":"{CTX_A}","source":"doc-1"}}"#),
        )
        .unwrap();
        for image_landed in [false, true] {
            if image_landed {
                std::fs::write(target.join(format!("{CTX_A}.ctx")), b"image-v1").unwrap();
            }
            drop(boot_hydrating(&target, Arc::clone(&hydrator)).unwrap());
            assert!(marker.exists(), "image landed: {image_landed}");
        }
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_resumed_family_follows_the_generation_unless_it_was_edited_here() {
        let (bucket, _writer) = shipped_bucket("resume-moved", true).await;
        let meta = format!("{CTX_A}.meta.json");
        let lane = format!("{CTX_A}.wal.jsonl");
        let untouched = scratch("resume-moved-untouched");
        let edited = scratch("resume-moved-edited");
        for target in [&untouched, &edited] {
            prepared(&bucket, target, "resume-moved").await.unwrap();
        }
        let renamed = meta_json(CTX_A, "renamed", "here");
        std::fs::write(edited.join(&meta), &renamed).unwrap();
        std::fs::write(untouched.join(&lane), b"landed before the cut").unwrap();

        let generation = bucket.join(format!("gen-{:020}", 1));
        for description in ["moved once", "moved twice"] {
            let moved = meta_json(CTX_A, "ctx_a", description);
            let complete = generation.join("complete");
            let mut manifest: Manifest =
                serde_json::from_slice(&std::fs::read(&complete).unwrap()).unwrap();
            let shipped = manifest.files.get_mut(&meta).unwrap();
            *shipped = ManifestFile {
                upload: shipped.upload,
                ..ManifestFile::of(moved.as_bytes())
            };
            manifest.lanes.remove(&lane);
            std::fs::write(&complete, serde_json::to_vec(&manifest).unwrap()).unwrap();
            let object = published_path(&bucket, 1, &meta);
            std::fs::write(object, &moved).unwrap();

            for (target, expected) in [(&untouched, &moved), (&edited, &renamed)] {
                claim_generation(2, &bucket, target, "resume-moved", Some(1));
                prepared(&bucket, target, "resume-moved").await.unwrap();
                assert_eq!(
                    &std::fs::read_to_string(target.join(&meta)).unwrap(),
                    expected
                );
                assert!(!target.join(&lane).exists());
            }
        }
        for dir in [bucket, untouched, edited] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_bucket_that_cannot_supply_the_owed_families_refuses_the_boot() {
        let (bucket, _writer) = shipped_bucket("resume-elsewhere", true).await;
        let target = scratch("resume-elsewhere-target");
        let first = prepared(&bucket, &target, "resume-elsewhere")
            .await
            .unwrap();
        claim_generation(2, &bucket, &target, "resume-elsewhere", Some(1));
        let empty = scratch("resume-elsewhere-empty");
        let (other, _) = shipped_bucket("resume-elsewhere-other", true).await;
        let configured = [
            (&empty, "resume-elsewhere"),
            (&empty, "another-bucket"),
            (&other, "another-bucket"),
        ];
        for (configured_bucket, tag) in configured {
            let error = prepare(
                &local_store(configured_bucket),
                &StorePath::default(),
                &url_of(tag),
                &target,
                false,
            )
            .await
            .expect_err("the owed family cannot come from this bucket");
            assert!(error.to_string().contains("still waits for 1"), "{error}");
        }

        first.ensure_context(CTX_A).unwrap();
        for (configured_bucket, tag) in configured {
            assert!(prepared(configured_bucket, &target, tag).await.is_none());
        }
        for dir in [bucket, target, empty, other] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_deletion_is_recorded_before_the_hydration_it_cancels_is_forgotten() {
        let (bucket, _writer) = shipped_bucket("delete-order", true).await;
        let target = scratch("delete-order-target");
        let hydrator = prepared(&bucket, &target, "delete-order").await.unwrap();
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        let in_flight = |state: StemState| {
            hydrator
                .inner
                .lock()
                .states
                .insert(CTX_A.to_string(), state);
            hydrator.settled.notify_all();
        };
        in_flight(StemState::InFlight);
        let recorded = std::thread::scope(|scope| {
            let deletion = scope.spawn(|| state.delete(CTX_A));
            let marker = target.join(format!("{CTX_A}.deleted"));
            let deadline = Instant::now() + Duration::from_secs(5);
            while !marker.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let recorded = marker.exists() && hydrating_marker_path(&target, CTX_A).exists();
            in_flight(StemState::Pending);
            deletion.join().unwrap().unwrap().unwrap();
            recorded
        });
        assert!(recorded, "a crash here must find the deletion on disk");
        assert!(!hydrating_marker_path(&target, CTX_A).exists());
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn boot_without_replication(dir: &FsPath) -> AppState {
        AppState::boot(dir.to_path_buf(), 64 * 1024 * 1024, None).unwrap()
    }

    #[tokio::test]
    async fn a_deletion_resumed_without_replication_stays_deleted_once_it_returns() {
        let (bucket, _writer) = shipped_bucket("resume-unset", true).await;
        let target = scratch("resume-unset-target");
        prepared(&bucket, &target, "resume-unset").await.unwrap();
        claim_generation(2, &bucket, &target, "resume-unset", Some(1));
        let deletion = target.join(format!("{CTX_A}.deleted"));
        std::fs::write(&deletion, b"").unwrap();

        let owed = hydrating_marker_path(&target, CTX_A);
        std::fs::remove_file(&owed).unwrap();
        std::fs::create_dir(&owed).unwrap();
        drop(boot_without_replication(&target));
        assert!(deletion.exists(), "still unfinished, so still marked");

        std::fs::remove_dir(&owed).unwrap();
        std::fs::write(&owed, b"").unwrap();
        drop(boot_without_replication(&target));
        assert!(!deletion.exists());
        assert!(prepared(&bucket, &target, "resume-unset").await.is_none());
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_context_deleted_without_replication_stays_deleted_once_it_returns() {
        let (bucket, _writer) = shipped_bucket("delete-unset", true).await;
        let target = scratch("delete-unset-target");
        let first = prepared(&bucket, &target, "delete-unset").await.unwrap();
        claim_generation(2, &bucket, &target, "delete-unset", Some(1));
        first.ensure_context(CTX_A).unwrap();
        std::fs::write(hydrating_marker_path(&target, CTX_A), b"").unwrap();

        let state = boot_without_replication(&target);
        state.delete(CTX_A).unwrap().unwrap();
        drop(state);
        assert!(prepared(&bucket, &target, "delete-unset").await.is_none());
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_restart_refuses_when_the_generation_it_still_needs_is_unavailable() {
        let (bucket, _writer) = shipped_bucket("resume-gone", true).await;
        let target = scratch("resume-gone-target");
        prepared(&bucket, &target, "resume-gone").await.unwrap();
        let store = local_store(&bucket);
        let boot = || async {
            prepare(
                &store,
                &StorePath::default(),
                &url_of("resume-gone"),
                &target,
                false,
            )
            .await
        };

        claim_generation(2, &bucket, &target, "resume-gone", None);
        let error = boot().await.expect_err("no generation to resume from");
        assert!(error.to_string().contains("does not name"), "{error}");

        claim_generation(2, &bucket, &target, "resume-gone", Some(1));
        let complete = bucket.join(format!("gen-{:020}", 1)).join("complete");
        std::fs::write(&complete, b"").unwrap();
        let error = boot().await.expect_err("a marker without a manifest");
        assert!(
            error.to_string().contains("no shipping manifest"),
            "{error}"
        );
        std::fs::remove_file(&complete).unwrap();
        let error = boot().await.expect_err("the generation is gone");
        assert!(
            error.to_string().contains("reading generation 1"),
            "{error}"
        );
        assert!(
            hydrating_marker_path(&target, CTX_A).exists(),
            "a refused boot must still know what it is owed"
        );
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_restart_stops_waiting_for_a_family_its_generation_no_longer_carries() {
        let (bucket, _writer) = shipped_bucket("resume-dropped", true).await;
        let target = scratch("resume-dropped-target");
        prepared(&bucket, &target, "resume-dropped").await.unwrap();
        claim_generation(2, &bucket, &target, "resume-dropped", Some(1));
        let dropped = hydrating_marker_path(&target, "deleted-by-the-old-writer");
        std::fs::write(&dropped, b"").unwrap();

        let resumed = prepared(&bucket, &target, "resume-dropped").await.unwrap();
        assert_eq!(resumed.context_stems(), [CTX_A.to_string()]);
        assert!(!dropped.exists());
        assert!(hydrating_marker_path(&target, CTX_A).exists());
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn hydration_reuses_matching_bytes_keeps_a_matching_tail_and_replaces_divergence() {
        let (bucket, writer) = shipped_bucket("reuse", true).await;
        let store = local_store(&bucket);
        let url = url_of("reuse");
        let target = scratch("reuse-target");

        // Seed the target as a cache-mode directory holding: the exact
        // shipped image, the shipped log plus a genuine appended tail,
        // and a relic file the lineage does not carry.
        let image = std::fs::read(writer.join(format!("{CTX_A}.ctx"))).unwrap();
        std::fs::write(target.join(format!("{CTX_A}.ctx")), &image).unwrap();
        let shipped_wal = std::fs::read(writer.join(format!("{CTX_A}.wal.jsonl"))).unwrap();
        std::fs::write(target.join(format!("{CTX_A}.wal.jsonl")), &shipped_wal).unwrap();
        wal::append_batch(
            &target.join(format!("{CTX_A}.wal.jsonl")),
            2,
            &[associate("tail")],
        )
        .unwrap();
        let with_tail = std::fs::read(target.join(format!("{CTX_A}.wal.jsonl"))).unwrap();
        assert!(with_tail.len() > shipped_wal.len());
        std::fs::write(target.join("ctx_b.ctx"), b"relic of a deleted context").unwrap();
        ship::write_replication_record(
            &target,
            &ship::ReplicationRecord {
                url: url.clone(),
                claimed_generation: None,
                claim_id: None,
                claims_since: None,
                hydrated_from: Some(1),
                hydrated_manifest: None,
                hydration_landed: false,
                pending_claim: None,
            },
        )
        .unwrap();

        let image_ino = ino(&target.join(format!("{CTX_A}.ctx")));
        let hydrator = prepare(&store, &StorePath::default(), &url, &target, false)
            .await
            .unwrap()
            .expect("a cache directory re-verifies");
        assert!(
            !target.join("ctx_b.ctx").exists(),
            "a relic the lineage does not carry is removed before boot could resurrect it"
        );
        hydrator.ensure_context(CTX_A).unwrap();
        assert_eq!(
            ino(&target.join(format!("{CTX_A}.ctx"))),
            image_ino,
            "matching bytes are reused in place, not re-downloaded"
        );
        assert_eq!(
            std::fs::read(target.join(format!("{CTX_A}.wal.jsonl"))).unwrap(),
            with_tail,
            "a log whose shipped prefix matches keeps its acknowledged tail"
        );

        // A diverged log (rewritten over the shipped offsets) is
        // replaced by the lineage's own bytes.
        let diverged_target = scratch("reuse-diverged");
        std::fs::write(
            diverged_target.join(format!("{CTX_A}.wal.jsonl")),
            b"not the shipped bytes",
        )
        .unwrap();
        ship::write_replication_record(
            &diverged_target,
            &ship::ReplicationRecord {
                url: url.clone(),
                claimed_generation: None,
                claim_id: None,
                claims_since: None,
                hydrated_from: Some(1),
                hydrated_manifest: None,
                hydration_landed: false,
                pending_claim: None,
            },
        )
        .unwrap();
        let hydrator = prepare(&store, &StorePath::default(), &url, &diverged_target, false)
            .await
            .unwrap()
            .expect("hydrates");
        hydrator.ensure_context(CTX_A).unwrap();
        assert_eq!(
            std::fs::read(diverged_target.join(format!("{CTX_A}.wal.jsonl"))).unwrap(),
            shipped_wal,
            "a diverged log is replaced by the shipped stream"
        );

        for dir in [bucket, target, diverged_target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Lane {
        Graph,
        Passages,
    }

    impl Lane {
        fn log(self) -> String {
            match self {
                Lane::Graph => format!("{CTX_A}.wal.jsonl"),
                Lane::Passages => format!("{CTX_A}.passages.wal.jsonl"),
            }
        }

        fn snapshot(self) -> String {
            match self {
                Lane::Graph => format!("{CTX_A}.ctx"),
                Lane::Passages => format!("{CTX_A}.passages.bin"),
            }
        }

        fn snapshot_bytes(self, history: &str, watermark: u64) -> Vec<u8> {
            match self {
                Lane::Graph => {
                    let mut context = taguru::context::Context::default();
                    context.associate(history, "wrote", "it", 1.0).unwrap();
                    context.set_applied_seq(watermark);
                    context.to_bytes()
                }
                Lane::Passages => {
                    let mut bytes = b"TAGURUS1".to_vec();
                    bytes.extend_from_slice(&watermark.to_le_bytes());
                    bytes.extend_from_slice(&1u32.to_le_bytes());
                    for chunk in [history, "text"] {
                        bytes.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
                        bytes.extend_from_slice(chunk.as_bytes());
                    }
                    bytes
                }
            }
        }
    }

    type Snapshot = (&'static str, u64);
    type Case = (
        &'static str,
        Option<Option<Snapshot>>,
        Option<Snapshot>,
        Option<Snapshot>,
        u64,
        bool,
    );

    fn lay_flushed_generation(
        bucket: &FsPath,
        generation: u64,
        lane: Lane,
        snapshot: Option<Snapshot>,
    ) {
        let root = bucket.join(format!("gen-{generation:020}"));
        std::fs::create_dir_all(bucket.join("fence")).unwrap();
        std::fs::write(
            bucket.join("fence").join(format!("{generation:020}")),
            b"{}",
        )
        .unwrap();
        let mut files = BTreeMap::from([
            (
                format!("{CTX_A}.ctx"),
                Lane::Graph.snapshot_bytes("base", 1),
            ),
            (
                format!("{CTX_A}.meta.json"),
                meta_json(CTX_A, "ctx_a", "d").into_bytes(),
            ),
        ]);
        if let Some((history, watermark)) = snapshot {
            files.insert(lane.snapshot(), lane.snapshot_bytes(history, watermark));
        }
        let store_root = ship::gen_root(&StorePath::default(), generation);
        let files = files
            .into_iter()
            .map(|(name, bytes)| {
                let extent = ManifestFile {
                    upload: Some(0),
                    ..ManifestFile::of(&bytes)
                };
                let object = bucket.join(extent.key(&store_root, &name).as_ref());
                std::fs::create_dir_all(object.parent().unwrap()).unwrap();
                std::fs::write(object, bytes).unwrap();
                (name, extent)
            })
            .collect();
        let manifest = Manifest {
            generation,
            files,
            lanes: BTreeMap::from([(
                lane.log(),
                ManifestLane {
                    series: 1,
                    segments: 0,
                    len: 0,
                    crc: 0,
                    seq: 0,
                    incarnation: Default::default(),
                },
            )]),
            held_back: BTreeMap::new(),
        };
        std::fs::write(
            root.join("complete"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("retired"), b"").unwrap();
    }

    fn lay_former_writer(
        bucket: &FsPath,
        target: &FsPath,
        tag: &str,
        lane: Lane,
        snapshot: Option<Snapshot>,
        first_tail_seq: u64,
    ) -> Vec<u8> {
        if let Some((history, watermark)) = snapshot {
            std::fs::write(
                target.join(lane.snapshot()),
                lane.snapshot_bytes(history, watermark),
            )
            .unwrap();
        }
        let log = target.join(lane.log());
        wal::append_batch(&log, first_tail_seq, &[associate("t0"), associate("t1")]).unwrap();
        claim_generation(1, bucket, target, tag, Some(0));
        std::fs::read(&log).unwrap()
    }

    #[tokio::test]
    async fn an_empty_shipped_log_keeps_only_a_tail_that_continues_the_lineage() {
        let base = Some(("base", 3));
        let ahead = Some(("ahead", 5));
        let foreign = Some(("foreign", 4));
        let cases: [Case; 12] = [
            ("diverged", Some(base), foreign, base, 4, false),
            (
                "diverged-same-seq",
                Some(base),
                Some(("foreign", 3)),
                base,
                4,
                false,
            ),
            ("same-snapshot", None, base, base, 4, true),
            ("same-snapshot-gap", None, base, base, 5, true),
            ("flushed-unshipped", Some(base), base, ahead, 4, true),
            ("flushed-overlap", Some(base), base, ahead, 2, true),
            ("flushed-gap", Some(base), base, ahead, 5, false),
            ("flushed-diverged", Some(base), foreign, ahead, 4, false),
            ("flushed-no-proof", None, base, ahead, 4, false),
            ("never-snapshotted", None, None, None, 1, true),
            ("first-snapshot", Some(None), None, ahead, 1, true),
            ("first-snapshot-gap", Some(None), None, ahead, 2, false),
        ];
        for lane in [Lane::Graph, Lane::Passages] {
            for (name, last_shipped_here, lineage, local, first_tail_seq, kept) in cases {
                if matches!(lane, Lane::Graph) && lineage.is_none() {
                    continue;
                }
                let tag = format!("tail-{lane:?}-{name}");
                let bucket = scratch(&format!("{tag}-bucket"));
                let target = scratch(&format!("{tag}-target"));
                if let Some(snapshot) = last_shipped_here {
                    lay_flushed_generation(&bucket, 1, lane, snapshot);
                }
                lay_flushed_generation(&bucket, 2, lane, lineage);
                let tail = lay_former_writer(&bucket, &target, &tag, lane, local, first_tail_seq);

                let hydrator = prepared(&bucket, &target, &tag).await.expect("hydrates");
                drop(hydrator);
                claim_generation(3, &bucket, &target, &tag, Some(2));
                let hydrator = prepared(&bucket, &target, &tag).await.expect("resumes");
                hydrator.ensure_context(CTX_A).unwrap();

                assert_tail(&target, lane, &tail, kept, &tag);
                assert_eq!(
                    std::fs::read(target.join(lane.snapshot())).ok(),
                    lineage.map(|(history, watermark)| lane.snapshot_bytes(history, watermark)),
                    "{tag}: the snapshot is the lineage's"
                );
                for dir in [bucket, target] {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
    }

    fn set_aside(target: &FsPath) -> Vec<(String, Vec<u8>)> {
        let Ok(entries) = std::fs::read_dir(target.join(SET_ASIDE_LOGS)) else {
            return Vec::new();
        };
        entries
            .map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_str().unwrap();
                let (_, log) = name.split_once('-').unwrap();
                (log.to_string(), std::fs::read(&path).unwrap())
            })
            .collect()
    }

    fn assert_tail(target: &FsPath, lane: Lane, tail: &[u8], kept: bool, case: &str) {
        let log = std::fs::read(target.join(lane.log())).unwrap_or_default();
        let (expected, aside) = match kept {
            true => (tail.to_vec(), Vec::new()),
            false => (Vec::new(), vec![(lane.log(), tail.to_vec())]),
        };
        assert_eq!(log, expected, "{case}: the log");
        assert_eq!(set_aside(target), aside, "{case}: what was set aside");
    }

    fn edit_manifest(bucket: &FsPath, generation: u64, edit: impl FnOnce(&mut Manifest)) {
        let complete = bucket
            .join(format!("gen-{generation:020}"))
            .join("complete");
        let mut manifest = serde_json::from_slice(&std::fs::read(&complete).unwrap()).unwrap();
        edit(&mut manifest);
        std::fs::write(&complete, serde_json::to_vec(&manifest).unwrap()).unwrap();
    }

    fn drop_digests(bucket: &FsPath, generation: u64) {
        edit_manifest(bucket, generation, |manifest| {
            for extent in manifest.files.values_mut() {
                extent.sha256 = None;
            }
        });
    }

    fn unlist_log(bucket: &FsPath, generation: u64, lane: Lane) {
        edit_manifest(bucket, generation, |manifest| {
            manifest.lanes.remove(&lane.log()).unwrap();
        });
    }

    fn claim_as_recorded(generation: u64, bucket: &FsPath, target: &FsPath, tag: &str) {
        let before = ship::read_replication_record(target).unwrap().unwrap();
        claim_generation(generation, bucket, target, tag, None);
        ship::write_replication_record(target, &before.with_claim(&url_of(tag), generation))
            .unwrap();
    }

    #[tokio::test]
    async fn a_log_the_bucket_never_listed_is_kept_only_when_it_continues_the_lineage() {
        let base = Some(("base", 3));
        let ahead = Some(("ahead", 5));
        for lane in [Lane::Graph, Lane::Passages] {
            for (name, listed_before, lineage, local, first_tail_seq, kept) in [
                ("never-written", Some(false), base, base, 4, true),
                ("same-snapshot-gap", Some(false), base, base, 5, false),
                ("flushed-unshipped", Some(false), base, ahead, 4, true),
                ("flushed-gap", Some(false), base, ahead, 5, false),
                ("foreign", Some(false), Some(("foreign", 4)), base, 4, false),
                ("context-recreated", Some(true), base, base, 4, false),
                ("no-proof", None, base, base, 4, false),
            ] {
                let tag = format!("unlisted-{lane:?}-{name}");
                let bucket = scratch(&format!("{tag}-bucket"));
                let target = scratch(&format!("{tag}-target"));
                if let Some(listed) = listed_before {
                    lay_flushed_generation(&bucket, 1, lane, base);
                    if !listed {
                        unlist_log(&bucket, 1, lane);
                    }
                }
                lay_flushed_generation(&bucket, 2, lane, lineage);
                unlist_log(&bucket, 2, lane);
                let tail = lay_former_writer(&bucket, &target, &tag, lane, local, first_tail_seq);

                prepared(&bucket, &target, &tag).await.expect("hydrates");
                assert_tail(&target, lane, &tail, kept, &format!("{tag}: hydrated"));
                prepared(&bucket, &target, &tag).await.expect("resumes");
                claim_as_recorded(3, &bucket, &target, &tag);
                let hydrator = prepared(&bucket, &target, &tag).await.expect("resumes");
                hydrator.ensure_context(CTX_A).unwrap();

                assert_tail(&target, lane, &tail, kept, &tag);
                assert_eq!(
                    std::fs::read(target.join(lane.snapshot())).ok(),
                    lineage.map(|(history, watermark)| lane.snapshot_bytes(history, watermark)),
                    "{tag}: the snapshot is the lineage's"
                );
                for dir in [bucket, target] {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
    }

    #[tokio::test]
    async fn a_first_passage_log_is_kept_unless_another_writer_made_the_context() {
        for (case, held_before, first_tail_seq, kept) in [
            ("shipped-here", true, 1, true),
            ("snapshot-lost", true, 4, false),
            ("foreign", false, 1, false),
        ] {
            let tag = format!("unlisted-first-passages-{case}");
            let bucket = scratch(&format!("{tag}-bucket"));
            let target = scratch(&format!("{tag}-target"));
            for generation in [1, 2] {
                lay_flushed_generation(&bucket, generation, Lane::Passages, None);
                unlist_log(&bucket, generation, Lane::Passages);
            }
            if !held_before {
                edit_manifest(&bucket, 1, |manifest| manifest.files.clear());
            }
            let tail =
                lay_former_writer(&bucket, &target, &tag, Lane::Passages, None, first_tail_seq);

            let hydrator = prepared(&bucket, &target, &tag).await.expect("hydrates");
            hydrator.ensure_context(CTX_A).unwrap();

            assert_tail(&target, Lane::Passages, &tail, kept, &tag);
            for dir in [bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_log_or_snapshot_gone_from_the_lineage_shows_that_the_context_was_recreated() {
        let base = Some(("base", 3));
        for (written_here, gone) in [
            (Lane::Passages, Lane::Graph.log()),
            (Lane::Graph, Lane::Passages.log()),
            (Lane::Graph, Lane::Passages.snapshot()),
        ] {
            let tag = format!("unlisted-sibling-{gone}");
            let bucket = scratch(&format!("{tag}-bucket"));
            let target = scratch(&format!("{tag}-target"));
            for generation in [1, 2] {
                lay_flushed_generation(&bucket, generation, Lane::Graph, base);
                unlist_log(&bucket, generation, Lane::Graph);
            }
            edit_manifest(&bucket, 1, |manifest| {
                if gone.ends_with(".wal.jsonl") {
                    let lane = ManifestLane {
                        series: 0,
                        segments: 0,
                        len: 0,
                        crc: 0,
                        seq: 0,
                        incarnation: Default::default(),
                    };
                    manifest.lanes.insert(gone.clone(), lane);
                } else {
                    manifest
                        .files
                        .insert(gone.clone(), ManifestFile::of(b"passages"));
                }
            });
            let (local, first_tail_seq) = match written_here {
                Lane::Graph => (base, 4),
                Lane::Passages => (None, 1),
            };
            let tail =
                lay_former_writer(&bucket, &target, &tag, written_here, local, first_tail_seq);

            prepared(&bucket, &target, &tag).await.expect("hydrates");

            assert_tail(&target, written_here, &tail, false, &tag);
            for dir in [bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn an_unfinished_import_stays_reported_beside_the_log_that_holds_its_half() {
        for (case, first_tail_seq, listed, kept) in [
            ("unlisted", 4, false, true),
            ("listed", 4, true, true),
            ("set-aside", 5, false, false),
            ("emptied", 4, true, false),
        ] {
            let tag = format!("import-beside-{case}");
            let bucket = scratch(&format!("{tag}-bucket"));
            let target = scratch(&format!("{tag}-target"));
            for generation in [1, 2] {
                lay_flushed_generation(&bucket, generation, Lane::Graph, Some(("base", 3)));
                if !listed {
                    unlist_log(&bucket, generation, Lane::Graph);
                }
            }
            let ahead = Some(("ahead", 5));
            lay_former_writer(&bucket, &target, &tag, Lane::Graph, ahead, first_tail_seq);
            if case == "emptied" {
                std::fs::write(target.join(Lane::Graph.log()), b"").unwrap();
            }
            let marker = crate::registry::import_marker_path(&target, CTX_A, "doc-1");
            std::fs::write(&marker, b"{}").unwrap();

            prepared(&bucket, &target, &tag).await.expect("hydrates");

            assert_eq!(marker.exists(), kept, "{case}");
            for dir in [bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_cut_off_hydration_starts_over_when_the_fence_returns_to_the_former_claim() {
        let tag = "fence-returned";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        let base = Some(("base", 3));
        for generation in [1, 2] {
            lay_flushed_generation(&bucket, generation, Lane::Graph, base);
            unlist_log(&bucket, generation, Lane::Graph);
        }
        let other_image = format!("{CTX_B}.ctx");
        let bytes = Lane::Graph.snapshot_bytes("other", 1);
        let extent = ManifestFile {
            upload: Some(0),
            ..ManifestFile::of(&bytes)
        };
        let root = ship::gen_root(&StorePath::default(), 1);
        let object = bucket.join(extent.key(&root, &other_image).as_ref());
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::write(object, &bytes).unwrap();
        edit_manifest(&bucket, 1, |manifest| {
            manifest.files.insert(other_image.clone(), extent);
        });
        let tail = lay_former_writer(&bucket, &target, tag, Lane::Graph, base, 4);
        std::fs::write(target.join(&other_image), &bytes).unwrap();
        let sidecar = published_path(&bucket, 2, &format!("{CTX_A}.meta.json"));
        std::fs::write(sidecar, b"rotten").unwrap();
        try_prepared(&bucket, &target, tag)
            .await
            .expect_err("a shared file cannot be verified");
        assert!(!target.join(&other_image).exists());

        std::fs::remove_file(bucket.join("fence").join(format!("{:020}", 2))).unwrap();
        std::fs::remove_dir_all(bucket.join(format!("gen-{:020}", 2))).unwrap();
        let hydrator = prepared(&bucket, &target, tag)
            .await
            .expect("an interrupted hydration is no warm restart");
        hydrator.ensure_context(CTX_B).unwrap();

        assert_eq!(std::fs::read(target.join(&other_image)).unwrap(), bytes);
        assert_tail(&target, Lane::Graph, &tail, true, tag);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_retry_judges_a_log_by_the_former_shipment_even_if_the_first_attempt_did_not() {
        let tag = "retry-former-shipment";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        let base = Some(("base", 3));
        for generation in [1, 2, 3, 4] {
            lay_flushed_generation(&bucket, generation, Lane::Graph, base);
        }
        unlist_log(&bucket, 1, Lane::Graph);
        unlist_log(&bucket, 4, Lane::Graph);
        edit_manifest(&bucket, 3, |manifest| {
            manifest.lanes.get_mut(&Lane::Graph.log()).unwrap().len = 1;
        });
        let set_aside_generation_4 = [
            (bucket.join("fence").join(format!("{:020}", 4)), "fence-4"),
            (bucket.join(format!("gen-{:020}", 4)), "gen-4"),
        ];
        for (path, kept) in &set_aside_generation_4 {
            std::fs::rename(path, bucket.join(kept)).unwrap();
        }
        let tail = lay_former_writer(&bucket, &target, tag, Lane::Graph, base, 4);
        let hydrated: Manifest = serde_json::from_slice(
            &std::fs::read(bucket.join(format!("gen-{:020}", 1)).join("complete")).unwrap(),
        )
        .unwrap();
        ship::write_replication_record(
            &target,
            &ship::ReplicationRecord {
                claimed_generation: Some(2),
                hydrated_from: Some(1),
                hydrated_manifest: Some(hydrated.digest()),
                ..ship::read_replication_record(&target).unwrap().unwrap()
            },
        )
        .unwrap();
        let sidecar = published_path(&bucket, 3, &format!("{CTX_A}.meta.json"));
        std::fs::write(sidecar, b"rotten").unwrap();
        try_prepared(&bucket, &target, tag)
            .await
            .expect_err("a shared file cannot be verified");

        for (path, kept) in &set_aside_generation_4 {
            std::fs::rename(bucket.join(kept), path).unwrap();
        }
        prepared(&bucket, &target, tag).await.expect("hydrates");

        assert_tail(&target, Lane::Graph, &tail, false, tag);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_claim_from_before_a_bucket_rollback_does_not_vouch_after_a_cut_off_hydration() {
        let tag = "rolled-back";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        lay_flushed_generation(&bucket, 2, Lane::Graph, Some(("base", 3)));
        lay_former_writer(&bucket, &target, tag, Lane::Graph, None, 4);
        claim_generation(3, &bucket, &target, tag, Some(0));
        std::fs::remove_file(bucket.join("fence").join(format!("{:020}", 3))).unwrap();
        let sidecar = published_path(&bucket, 2, &format!("{CTX_A}.meta.json"));
        let intact = std::fs::read(&sidecar).unwrap();
        std::fs::write(&sidecar, b"rotten").unwrap();
        prepare(
            &local_store(&bucket),
            &StorePath::default(),
            &url_of(tag),
            &target,
            true,
        )
        .await
        .expect_err("a shared file cannot be verified");
        std::fs::write(&sidecar, intact).unwrap();

        lay_flushed_generation(&bucket, 3, Lane::Graph, Some(("foreign", 4)));

        assert!(
            prepared(&bucket, &target, tag).await.is_some(),
            "generation 3 is another writer's, not this directory's own"
        );
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_generation_that_only_shares_our_number_does_not_vouch_for_a_tail() {
        for (claim_id, kept) in [(Some("ours".to_string()), false), (None, true)] {
            let tag = format!("shared-number-{kept}");
            let bucket = scratch(&format!("{tag}-bucket"));
            let target = scratch(&format!("{tag}-target"));
            lay_flushed_generation(&bucket, 1, Lane::Graph, Some(("foreign", 4)));
            let local = Some(("ahead", 5));
            let tail = lay_former_writer(&bucket, &target, &tag, Lane::Graph, local, 5);
            lay_flushed_generation(&bucket, 2, Lane::Graph, Some(("foreign", 4)));
            let record = ship::ReplicationRecord {
                claim_id,
                ..recorded(&target)
            };
            ship::write_replication_record(&target, &record).unwrap();

            claimed_at_boot(&local_store(&bucket), &target, &tag, true)
                .await
                .expect("the operator gave up the local data");

            assert_tail(&target, Lane::Graph, &tail, kept, &tag);
            for dir in [bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_replica_drops_a_log_the_lineage_does_not_list() {
        let tag = "unlisted-replica";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        lay_flushed_generation(&bucket, 2, Lane::Graph, Some(("base", 3)));
        unlist_log(&bucket, 2, Lane::Graph);
        lay_former_writer(&bucket, &target, tag, Lane::Graph, Some(("base", 3)), 4);

        prepare_replica(
            &local_store(&bucket),
            &StorePath::default(),
            &url_of(tag),
            &target,
        )
        .await
        .expect("a former writer's directory converts");

        assert!(!target.join(Lane::Graph.log()).exists());
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_tail_is_judged_against_snapshots_shipped_without_a_digest() {
        for numbered in [true, false] {
            let tag = format!("tail-undigested-{numbered}");
            let bucket = scratch(&format!("{tag}-bucket"));
            let target = scratch(&format!("{tag}-target"));
            for generation in [1, 2] {
                lay_flushed_generation(&bucket, generation, Lane::Graph, Some(("base", 3)));
                if !numbered {
                    rewrite_as_a_pre_1277_generation(&bucket, generation);
                }
                drop_digests(&bucket, generation);
            }
            let tail =
                lay_former_writer(&bucket, &target, &tag, Lane::Graph, Some(("ahead", 5)), 4);

            prepared(&bucket, &target, &tag).await.expect("hydrates");

            assert_tail(&target, Lane::Graph, &tail, true, &tag);
            for dir in [bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_successor_reaching_our_last_shipped_sequence_is_no_proof_it_holds_our_records() {
        let tag = "tail-equal-watermark";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        let base = Some(("base", 3));
        lay_flushed_generation(&bucket, 1, Lane::Graph, base);
        lay_flushed_generation(&bucket, 2, Lane::Graph, Some(("foreign", 5)));
        lay_former_writer(&bucket, &target, tag, Lane::Graph, base, 4);
        let log = target.join(Lane::Graph.log());
        let shipped = std::fs::read(&log).unwrap();
        edit_manifest(&bucket, 1, |manifest| {
            let lane = manifest.lanes.get_mut(&Lane::Graph.log()).unwrap();
            lane.len = shipped.len() as u64;
            lane.crc = crate::crc32c::crc32c(&shipped);
            lane.seq = 5;
        });
        wal::append_batch(&log, 6, &[associate("unshipped")]).unwrap();
        let tail = std::fs::read(&log).unwrap();

        prepared(&bucket, &target, tag).await.expect("hydrates");

        assert_tail(&target, Lane::Graph, &tail, false, tag);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn without_a_finished_baseline_only_our_own_or_the_hydrated_generation_vouches() {
        for (case, claimed, claims_since, hydrated_from, moved_since, kept) in [
            ("as-hydrated", Some(3), Some(3), Some(1), false, true),
            (
                "moved-since-hydration",
                Some(3),
                Some(3),
                Some(1),
                true,
                false,
            ),
            ("never-claimed", None, None, Some(1), false, true),
            ("never-claimed-moved", None, None, Some(1), true, false),
            ("own-earlier-claim", Some(3), Some(1), Some(0), true, true),
            (
                "foreign-earlier-claim",
                Some(3),
                Some(2),
                Some(0),
                false,
                false,
            ),
            (
                "previous-version-record",
                Some(3),
                None,
                Some(0),
                false,
                false,
            ),
        ] {
            let tag = format!("tail-unfinished-{case}");
            let bucket = scratch(&format!("{tag}-bucket"));
            let target = scratch(&format!("{tag}-target"));
            let base = Some(("base", 3));
            lay_flushed_generation(&bucket, 1, Lane::Graph, base);
            lay_flushed_generation(&bucket, 4, Lane::Graph, base);
            let tail =
                lay_former_writer(&bucket, &target, &tag, Lane::Graph, Some(("ahead", 5)), 4);
            let complete = bucket.join(format!("gen-{:020}", 1)).join("complete");
            let manifest: Manifest =
                serde_json::from_slice(&std::fs::read(complete).unwrap()).unwrap();
            claim_generation(3, &bucket, &target, &tag, None);
            ship::write_replication_record(
                &target,
                &ship::ReplicationRecord {
                    url: url_of(&tag),
                    claimed_generation: claimed,
                    claim_id: None,
                    claims_since,
                    hydrated_from,
                    hydrated_manifest: Some(manifest.digest()),
                    hydration_landed: false,
                    pending_claim: None,
                },
            )
            .unwrap();
            if moved_since {
                edit_manifest(&bucket, 1, |manifest| {
                    let other = manifest.files.values().next().copied().unwrap();
                    manifest.files.insert("oauth.json".to_string(), other);
                });
            }

            prepared(&bucket, &target, &tag).await.expect("hydrates");

            assert_tail(&target, Lane::Graph, &tail, kept, case);
            for dir in [bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_snapshot_that_moves_after_the_judgement_sets_the_log_aside() {
        for (lane, listed) in [
            (Lane::Graph, true),
            (Lane::Passages, true),
            (Lane::Graph, false),
            (Lane::Passages, false),
        ] {
            let tag = format!("tail-moved-later-{lane:?}-{listed}");
            let bucket = scratch(&format!("{tag}-bucket"));
            let target = scratch(&format!("{tag}-target"));
            let base = Some(("base", 3));
            for generation in [1, 2] {
                lay_flushed_generation(&bucket, generation, lane, base);
                if !listed {
                    unlist_log(&bucket, generation, lane);
                }
            }
            let tail = lay_former_writer(&bucket, &target, &tag, lane, base, 4);
            let hydrator = prepared(&bucket, &target, &tag).await.expect("hydrates");
            assert_tail(&target, lane, &tail, true, "judged");

            lay_flushed_generation(&bucket, 2, lane, Some(("foreign", 4)));
            std::fs::remove_file(target.join(lane.snapshot())).unwrap();
            hydrator.ensure_context(CTX_A).unwrap();

            assert_tail(&target, lane, &tail, false, &tag);
            for dir in [bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_directory_holding_only_logs_set_aside_hydrates_like_an_empty_one() {
        let (bucket, _writer) = shipped_bucket("only-set-aside", true).await;
        let target = scratch("only-set-aside-target");
        std::fs::write(target.join("a.wal.jsonl"), b"kept").unwrap();
        set_log_aside(&target, "a.wal.jsonl").unwrap();

        let hydrator = prepared(&bucket, &target, "only-set-aside").await;

        assert!(hydrator.is_some(), "must not boot as an empty local truth");
        let kept = vec![("a.wal.jsonl".to_string(), b"kept".to_vec())];
        assert_eq!(set_aside(&target), kept);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_boot_that_fails_after_judging_the_tails_does_not_lose_them_on_the_retry() {
        let base = Some(("base", 3));
        for (lineage, first_tail_seq, listed) in
            [(base, 4, true), (None, 1, true), (base, 4, false)]
        {
            let tag = format!("tail-retry-{first_tail_seq}-{listed}");
            let bucket = scratch(&format!("{tag}-bucket"));
            let target = scratch(&format!("{tag}-target"));
            for generation in [1, 2] {
                lay_flushed_generation(&bucket, generation, Lane::Passages, lineage);
                if !listed {
                    unlist_log(&bucket, generation, Lane::Passages);
                }
            }
            let tail = lay_former_writer(
                &bucket,
                &target,
                &tag,
                Lane::Passages,
                Some(("ahead", 5)),
                first_tail_seq,
            );
            let sidecar = published_path(&bucket, 2, &format!("{CTX_A}.meta.json"));
            let intact = std::fs::read(&sidecar).unwrap();
            std::fs::write(&sidecar, b"rotten").unwrap();
            try_prepared(&bucket, &target, &tag)
                .await
                .expect_err("a shared file cannot be verified");

            std::fs::write(&sidecar, intact).unwrap();
            prepared(&bucket, &target, &tag).await.expect("hydrates");

            assert_tail(&target, Lane::Passages, &tail, true, &tag);
            for dir in [bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_rotten_snapshot_sets_its_tail_aside_and_does_not_stop_the_boot() {
        let tag = "tail-rotten-snapshot";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        lay_flushed_generation(&bucket, 1, Lane::Graph, Some(("base", 3)));
        lay_flushed_generation(&bucket, 2, Lane::Graph, Some(("base", 3)));
        let tail = lay_former_writer(&bucket, &target, tag, Lane::Graph, Some(("ahead", 5)), 4);
        let snapshot = published_path(&bucket, 2, &Lane::Graph.snapshot());
        std::fs::write(snapshot, b"rotten").unwrap();

        let hydrator = prepared(&bucket, &target, tag).await.expect("hydrates");

        assert_tail(&target, Lane::Graph, &tail, false, tag);
        hydrator
            .ensure_context(CTX_A)
            .expect_err("only this context is unavailable");
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_snapshot_that_mismatches_during_the_judgement_is_read_again() {
        for (case, settles_on, log_len, kept) in [
            ("unchanged-after-all", ("base", 3), Some(0), true),
            ("replaced", ("foreign", 4), Some(0), false),
            ("log-restarted", ("base", 3), Some(1), false),
            ("log-unlisted", ("base", 3), None, false),
        ] {
            let tag = format!("tail-reread-{case}");
            let bucket = scratch(&format!("{tag}-bucket"));
            let target = scratch(&format!("{tag}-target"));
            let base = Some(("base", 3));
            lay_flushed_generation(&bucket, 1, Lane::Graph, base);
            lay_flushed_generation(&bucket, 2, Lane::Graph, base);
            let tail =
                lay_former_writer(&bucket, &target, &tag, Lane::Graph, Some(("ahead", 5)), 4);
            let snapshot = Lane::Graph.snapshot();
            std::fs::write(published_path(&bucket, 2, &snapshot), b"mismatch").unwrap();
            let mismatching = published_key(&bucket, 2, &snapshot);
            let shipping = bucket.clone();
            let store = interrupted_at(&bucket, mismatching, move || {
                let bytes = Lane::Graph.snapshot_bytes(settles_on.0, settles_on.1);
                let staged = shipping.join("staged");
                std::fs::write(&staged, &bytes).unwrap();
                std::fs::rename(staged, published_path(&shipping, 2, &snapshot)).unwrap();
                edit_manifest(&shipping, 2, |manifest| {
                    let extent = manifest.files.get_mut(&snapshot).unwrap();
                    *extent = ManifestFile {
                        upload: extent.upload,
                        ..ManifestFile::of(&bytes)
                    };
                    let log = Lane::Graph.log();
                    match log_len {
                        Some(len) => manifest.lanes.get_mut(&log).unwrap().len = len,
                        None => drop(manifest.lanes.remove(&log)),
                    }
                });
                Ok(())
            });

            let (root, url) = (StorePath::default(), url_of(&tag));
            let hydrator = prepare(&store, &root, &url, &target, false).await;

            hydrator.unwrap().expect("hydrates");
            assert_tail(&target, Lane::Graph, &tail, kept, case);
            for dir in [bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_former_generation_is_read_only_to_judge_a_tail_and_only_an_outage_refuses() {
        use std::os::unix::fs::PermissionsExt;
        let tag = "tail-former-generation";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        let no_tail = scratch(&format!("{tag}-no-tail"));
        lay_flushed_generation(&bucket, 1, Lane::Graph, Some(("base", 3)));
        lay_flushed_generation(&bucket, 2, Lane::Graph, Some(("base", 3)));
        let ahead = Some(("ahead", 5));
        let tail = lay_former_writer(&bucket, &target, tag, Lane::Graph, ahead, 4);
        lay_former_writer(&bucket, &no_tail, tag, Lane::Graph, ahead, 4);
        std::fs::write(no_tail.join(Lane::Graph.log()), b"").unwrap();
        let manifest = bucket.join(format!("gen-{:020}", 1)).join("complete");
        std::fs::write(&manifest, b"not a manifest").unwrap();

        std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o000)).unwrap();
        prepared(&bucket, &no_tail, tag).await.expect("hydrates");
        let unreachable = std::fs::read(&manifest).is_err();
        if unreachable {
            try_prepared(&bucket, &target, tag)
                .await
                .expect_err("an outage is not proof the tail diverged");
            assert_tail(&target, Lane::Graph, &tail, true, "outage");
        }
        std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o644)).unwrap();

        prepared(&bucket, &target, tag).await.expect("hydrates");
        assert_tail(&target, Lane::Graph, &tail, false, "unreadable manifest");
        for dir in [bucket, target, no_tail] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_log_continues_a_snapshot_only_when_its_first_record_replays_without_a_gap() {
        let dir = scratch("log-continues");
        let log = dir.join("log");
        wal::append_batch(&log, 6, &[associate("a"), associate("b")]).unwrap();
        let whole = std::fs::read(&log).unwrap();
        let first = whole.split_inclusive(|&byte| byte == b'\n').next().unwrap();
        let unterminated = &first[..first.len() - 1];
        let torn = &first[..first.len() - 2];
        let corrupt = [b"{}\n", first].concat();
        for (case, bytes, watermark, continues) in [
            ("adjacent", whole.as_slice(), 5, true),
            ("gap", &whole, 4, false),
            ("unterminated, adjacent", unterminated, 5, true),
            ("unterminated, gap", unterminated, 4, false),
            ("only a torn record", torn, 0, true),
            ("torn after a record", &[first, torn].concat(), 4, false),
            ("corrupt", &corrupt, 9, false),
        ] {
            assert_eq!(log_continues_from(bytes, watermark), continues, "{case}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_diverged_log_is_set_aside_before_the_shipped_one_replaces_it() {
        for (case, local, aside) in [
            ("diverged", Some("elsewhere"), true),
            ("behind", None, false),
        ] {
            let tag = format!("tail-replaced-{case}");
            let (bucket, _writer) = shipped_bucket(&tag, true).await;
            let target = scratch(&format!("{tag}-target"));
            let log = target.join(Lane::Graph.log());
            match local {
                Some(object) => drop(wal::append_batch(&log, 1, &[associate(object)]).unwrap()),
                None => std::fs::write(&log, b"").unwrap(),
            }
            let local = std::fs::read(&log).unwrap();
            claim_generation(0, &bucket, &target, &tag, Some(0));

            let hydrator = prepared(&bucket, &target, &tag).await.expect("hydrates");
            hydrator.ensure_context(CTX_A).unwrap();

            assert_ne!(std::fs::read(&log).unwrap(), local, "{case}");
            let expected = match aside {
                true => vec![(Lane::Graph.log(), local)],
                false => Vec::new(),
            };
            assert_eq!(set_aside(&target), expected, "{case}");
            for dir in [bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn logs_set_aside_in_the_same_instant_do_not_replace_each_other() {
        let dir = scratch("set-aside-twice");
        for round in 0..20u8 {
            std::fs::write(dir.join("a.wal.jsonl"), [round]).unwrap();
            set_log_aside(&dir, "a.wal.jsonl").unwrap();
        }
        let mut kept: Vec<_> = set_aside(&dir).into_iter().map(|(_, log)| log[0]).collect();
        kept.sort_unstable();
        assert_eq!(kept, (0..20).collect::<Vec<u8>>());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_set_aside_is_named_after_the_millisecond_it_was_moved_in() {
        let dir = scratch("set-aside-stamp");
        std::fs::write(dir.join("a.wal.jsonl"), b"log").unwrap();
        let millis_now = || {
            let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
            now.unwrap().as_millis()
        };

        let before = millis_now();
        set_log_aside(&dir, "a.wal.jsonl").unwrap();
        let after = millis_now();

        let mut kept = std::fs::read_dir(dir.join(SET_ASIDE_LOGS)).unwrap();
        let name = kept.next().unwrap().unwrap().file_name();
        let stamp = name.to_str().unwrap().strip_suffix("-a.wal.jsonl");
        let stamp: u128 = stamp.unwrap().parse().unwrap();
        assert!(
            (before..=after).contains(&stamp),
            "{before} {stamp} {after}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_set_aside_is_named_after_the_ones_of_the_same_instant() {
        let dir = scratch("set-aside-order");
        for taken in ["100-a.wal.jsonl", "101-a.wal.jsonl"] {
            std::fs::write(dir.join(taken), b"earlier").unwrap();
        }

        let free = first_free_name(&dir, 100, "a.wal.jsonl").unwrap();

        assert_eq!(free, dir.join("102-a.wal.jsonl"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_tail_outlives_a_local_snapshot_that_cannot_be_read() {
        let tag = "tail-unreadable-snapshot";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        lay_flushed_generation(&bucket, 2, Lane::Graph, Some(("base", 3)));
        let tail = lay_former_writer(&bucket, &target, tag, Lane::Graph, None, 4);
        std::fs::create_dir(target.join(Lane::Graph.snapshot())).unwrap();

        try_prepared(&bucket, &target, tag)
            .await
            .expect_err("an unreadable snapshot is not proof the tail diverged");

        assert_eq!(std::fs::read(target.join(Lane::Graph.log())).unwrap(), tail);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn only_a_missing_local_snapshot_counts_as_one_that_holds_nothing() {
        let target = scratch("snapshot-missing-or-unreadable");
        let (snapshot, log) = (Lane::Graph.snapshot(), Lane::Graph.log());
        wal::append_batch(&target.join(&log), 1, &[associate("t0")]).unwrap();
        let hydrator = Hydrator::new(
            local_store(&target),
            1,
            StorePath::default(),
            target.clone(),
            Manifest::default(),
            LanePolicy::KeepAckedTail,
        );
        assert!(
            hydrator
                .replays_over_local_snapshot(&snapshot, &log)
                .unwrap()
        );

        std::fs::create_dir(target.join(&snapshot)).unwrap();

        hydrator
            .replays_over_local_snapshot(&snapshot, &log)
            .expect_err("an unreadable snapshot may hold anything");
        let _ = std::fs::remove_dir_all(target);
    }

    #[tokio::test]
    async fn an_outage_while_a_tail_is_judged_refuses_the_boot_and_leaves_the_tail() {
        let tag = "tail-judged-in-an-outage";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        let base = Some(("base", 3));
        lay_flushed_generation(&bucket, 1, Lane::Graph, base);
        lay_flushed_generation(&bucket, 2, Lane::Graph, base);
        let ahead = Some(("ahead", 5));
        let tail = lay_former_writer(&bucket, &target, tag, Lane::Graph, ahead, 4);
        let snapshot = published_key(&bucket, 2, &Lane::Graph.snapshot());
        let store = interrupted_at(&bucket, snapshot, || {
            Err(object_store::Error::Generic {
                store: "test",
                source: "outage".into(),
            })
        });

        let (root, url) = (StorePath::default(), url_of(tag));
        let refused = prepare(&store, &root, &url, &target, false).await;

        assert!(refused.is_err(), "an outage is not a snapshot that moved");
        assert_tail(&target, Lane::Graph, &tail, true, tag);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_resumed_hydration_drops_a_tail_its_moved_generation_left_behind() {
        let tag = "tail-resume-moved";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        lay_flushed_generation(&bucket, 2, Lane::Graph, Some(("base", 3)));
        lay_former_writer(&bucket, &target, tag, Lane::Graph, Some(("base", 3)), 4);
        prepared(&bucket, &target, tag).await.expect("hydrates");
        claim_generation(3, &bucket, &target, tag, Some(2));
        lay_flushed_generation(&bucket, 2, Lane::Graph, Some(("foreign", 4)));

        let hydrator = prepared(&bucket, &target, tag).await.expect("resumes");
        hydrator.ensure_context(CTX_A).unwrap();

        assert_eq!(std::fs::read(target.join(Lane::Graph.log())).unwrap(), b"");
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_replica_boot_is_always_a_cache_never_a_claimant_and_never_foreign_truth() {
        let (bucket, writer) = shipped_bucket("replica-table", false).await;
        let store = local_store(&bucket);
        let url = url_of("replica-table");

        // Real data, no record: somebody's truth — refused, even
        // though the same directory would boot fine as a writer.
        let foreign = scratch("replica-foreign");
        std::fs::write(foreign.join("mine.ctx"), b"local truth").unwrap();
        let error = prepare_replica(&store, &StorePath::default(), &url, &foreign)
            .await
            .expect_err("a replica must not consume a directory that is not a cache");
        assert!(error.to_string().contains("not a cache"), "{error}");

        // The bucket's newest writer's own directory: demoting it
        // would discard its un-shipped tail — refused.
        let error = prepare_replica(&store, &StorePath::default(), &url, &writer)
            .await
            .expect_err("the current writer's directory must not demote");
        assert!(error.to_string().contains("newest writer"), "{error}");

        // No takeover guard applies: the writer above is un-retired
        // and freshly alive, yet an EMPTY directory replicates freely
        // (a replica deposes nobody).
        let target = scratch("replica-table-target");
        let hydrator = prepare_replica(&store, &StorePath::default(), &url, &target)
            .await
            .expect("an empty directory replicates a live lineage without ceremony");
        assert_eq!(hydrator.generation(), Some(1));
        let record = ship::read_replication_record(&target).unwrap().unwrap();
        assert_eq!(record.hydrated_from, Some(1));
        assert_eq!(record.claimed_generation, None);

        // A FORMER writer (its claim deposed by a newer fence) demotes
        // freely, and the demotion clears the stale claim.
        std::fs::write(bucket.join("fence").join(format!("{:020}", 9)), b"{}").unwrap();
        let deposed = prepare_replica(&store, &StorePath::default(), &url, &writer)
            .await
            .expect("a deposed writer's directory demotes to a cache");
        assert_eq!(deposed.generation(), Some(1));
        let record = ship::read_replication_record(&writer).unwrap().unwrap();
        assert_eq!(
            record.claimed_generation, None,
            "the stale claim is dropped"
        );

        for dir in [bucket, writer, foreign, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_replica_truncates_an_acked_tail_where_a_writer_cache_keeps_it() {
        let (bucket, writer) = shipped_bucket("replica-tail", true).await;
        let store = local_store(&bucket);
        let url = url_of("replica-tail");

        // Seed a cache directory holding the shipped log PLUS a
        // genuine acked tail — exactly the writer-cache reuse case.
        let target = scratch("replica-tail-target");
        let shipped_wal = std::fs::read(writer.join(format!("{CTX_A}.wal.jsonl"))).unwrap();
        std::fs::write(target.join(format!("{CTX_A}.wal.jsonl")), &shipped_wal).unwrap();
        wal::append_batch(
            &target.join(format!("{CTX_A}.wal.jsonl")),
            2,
            &[associate("tail")],
        )
        .unwrap();
        ship::write_replication_record(
            &target,
            &ship::ReplicationRecord {
                url: url.clone(),
                claimed_generation: None,
                claim_id: None,
                claims_since: None,
                hydrated_from: Some(1),
                hydrated_manifest: None,
                hydration_landed: false,
                pending_claim: None,
            },
        )
        .unwrap();

        let hydrator = prepare_replica(&store, &StorePath::default(), &url, &target)
            .await
            .expect("a cache re-verifies");
        hydrator.ensure_context(CTX_A).unwrap();
        assert_eq!(
            std::fs::read(target.join(format!("{CTX_A}.wal.jsonl"))).unwrap(),
            shipped_wal,
            "a replica serves the shipped stream exactly: the tail is truncated away"
        );

        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// The exact-length boundary of the test above: a local tail that
    /// matches the shipped extent BYTE FOR BYTE (`local.len() ==
    /// shipped`, not `>`) must not be truncated — a `>`->`>=` mutant
    /// would still open the file for writing (to `set_len` it to the
    /// same length). Read-only permissions turn "would touch it" into
    /// a loud failure instead of a silent same-size no-op, matching
    /// the read-only-directory pattern this suite already uses
    /// elsewhere (e.g. `registry/lifecycle.rs`'s permission tests) —
    /// same technique, a file instead of a directory.
    #[tokio::test]
    async fn fetch_lane_if_stale_does_not_touch_a_tail_that_exactly_matches_the_shipped_extent() {
        use std::os::unix::fs::PermissionsExt;
        let (bucket, writer) = shipped_bucket("replica-tail-exact", true).await;
        let store = local_store(&bucket);
        let url = url_of("replica-tail-exact");

        let target = scratch("replica-tail-exact-target");
        let shipped_wal = std::fs::read(writer.join(format!("{CTX_A}.wal.jsonl"))).unwrap();
        let wal_path = target.join(format!("{CTX_A}.wal.jsonl"));
        std::fs::write(&wal_path, &shipped_wal).unwrap();
        ship::write_replication_record(
            &target,
            &ship::ReplicationRecord {
                url: url.clone(),
                claimed_generation: None,
                claim_id: None,
                claims_since: None,
                hydrated_from: Some(1),
                hydrated_manifest: None,
                hydration_landed: false,
                pending_claim: None,
            },
        )
        .unwrap();

        let hydrator = prepare_replica(&store, &StorePath::default(), &url, &target)
            .await
            .expect("a cache re-verifies");

        std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        hydrator
            .ensure_context(CTX_A)
            .expect("an exact-length match must never try to open the file for writing");
        std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(std::fs::read(&wal_path).unwrap(), shipped_wal);

        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_replica_with_nothing_to_tail_serves_what_it_has_and_waits() {
        // A virgin bucket: an empty replica boots unprovisioned (and
        // the tailer will provision it when a lineage appears).
        let empty_bucket = scratch("replica-virgin-bucket");
        let store = local_store(&empty_bucket);
        let target = scratch("replica-virgin-target");
        let hydrator = prepare_replica(&store, &StorePath::default(), &url_of("virgin-r"), &target)
            .await
            .expect("a virgin bucket replicates as empty");
        assert_eq!(hydrator.generation(), None);
        assert!(hydrator.drained(), "nothing pending");
        hydrator.ensure_context("anything").unwrap();

        // An unreachable bucket: a cache serves its last watermark
        // degraded; an empty directory has nothing to serve — refused.
        // (A merely-ABSENT local path lists as empty — i.e. virgin —
        // so "unreachable" here is the path turning into a file, which
        // errors every listing the way a dead endpoint would.)
        let (unreachable, gone) = unreachable_store("replica-gone-bucket");
        let cache = scratch("replica-degraded-cache");
        std::fs::write(cache.join("ctx_a.ctx"), b"cached image").unwrap();
        ship::write_replication_record(
            &cache,
            &ship::ReplicationRecord {
                url: url_of("gone"),
                claimed_generation: None,
                claim_id: None,
                claims_since: None,
                hydrated_from: Some(1),
                hydrated_manifest: None,
                hydration_landed: false,
                pending_claim: None,
            },
        )
        .unwrap();
        let degraded =
            prepare_replica(&unreachable, &StorePath::default(), &url_of("gone"), &cache)
                .await
                .expect("a cache boots degraded when the bucket is unreachable");
        assert_eq!(degraded.generation(), None);
        assert_eq!(
            std::fs::read(cache.join("ctx_a.ctx")).unwrap(),
            b"cached image",
            "nothing is wiped while unprovisioned"
        );
        let empty = scratch("replica-degraded-empty");
        let error = prepare_replica(&unreachable, &StorePath::default(), &url_of("gone"), &empty)
            .await
            .expect_err("an empty replica with no bucket has nothing to serve");
        assert!(error.to_string().contains("nothing to serve"), "{error}");

        // An UNVERIFIED conversion (a record without `hydrated_from` —
        // phase one of the two-phase write) is not a cache yet: with
        // the bucket unreachable there is nothing honest to serve.
        let half = scratch("replica-degraded-half");
        std::fs::write(half.join("ctx_a.ctx"), b"a demoted writer's bytes").unwrap();
        ship::write_replication_record(
            &half,
            &ship::ReplicationRecord {
                url: url_of("gone"),
                claimed_generation: None,
                claim_id: None,
                claims_since: None,
                hydrated_from: None,
                hydrated_manifest: None,
                hydration_landed: false,
                pending_claim: None,
            },
        )
        .unwrap();
        let error = prepare_replica(&unreachable, &StorePath::default(), &url_of("gone"), &half)
            .await
            .expect_err("an unverified conversion must not serve degraded");
        assert!(
            error.to_string().contains("not yet a verified cache"),
            "{error}"
        );

        let _ = std::fs::remove_file(&gone);
        for dir in [empty_bucket, target, cache, empty, half] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn the_verified_watermark_advances_only_after_hydration_lands() {
        let (bucket, writer) = shipped_bucket("two-phase", true).await;
        let store = local_store(&bucket);
        let url = url_of("two-phase");
        let target = scratch("two-phase-target");

        // Break the shared hydration: the manifest names a meta whose
        // object is gone (set aside, as a mid-upload crash or an
        // eventually-consistent read would present it).
        let meta_key = published_path(&bucket, 1, &format!("{CTX_A}.meta.json"));
        let aside = bucket.join("meta-aside");
        std::fs::rename(&meta_key, &aside).unwrap();

        let error = prepare_replica(&store, &StorePath::default(), &url, &target)
            .await
            .expect_err("a shared hydration that cannot land refuses the boot");
        assert!(
            error.to_string().contains(&format!("{CTX_A}.meta.json")),
            "{error}"
        );
        let record = ship::read_replication_record(&target)
            .unwrap()
            .expect("phase one marked the directory as this URL's replica workspace");
        assert_eq!(
            record.hydrated_from, None,
            "the verified watermark must not advance past a failed hydration"
        );

        // The object returns; the same boot completes and phase two
        // records the verified generation.
        std::fs::rename(&aside, &meta_key).unwrap();
        let hydrator = prepare_replica(&store, &StorePath::default(), &url, &target)
            .await
            .expect("the retry hydrates");
        assert_eq!(hydrator.generation(), Some(1));
        let record = ship::read_replication_record(&target).unwrap().unwrap();
        assert_eq!(record.hydrated_from, Some(1));

        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn retarget_diffs_families_vetoes_vanished_and_revives_readded_ones() {
        let (bucket, _writer) = shipped_bucket("retarget", true).await;
        let store = local_store(&bucket);
        let url = url_of("retarget");
        let target = scratch("retarget-target");
        let hydrator = prepare_replica(&store, &StorePath::default(), &url, &target)
            .await
            .expect("hydrates");
        hydrator.ensure_context(CTX_A).unwrap();
        assert!(hydrator.drained());

        let generation_root = ship::gen_root(&StorePath::default(), 1);
        let manifest = ship::read_manifest(store.as_ref(), &generation_root)
            .await
            .unwrap()
            .expect("the shipped generation carries a manifest");

        // The same manifest again: nothing is stale, nothing vanished.
        let report = hydrator.retarget(1, generation_root.clone(), manifest.clone());
        assert!(report.stale.is_empty(), "{report:?}");
        assert!(report.vanished.is_empty(), "{report:?}");

        // A moved lane slice marks the family stale.
        let mut moved = manifest.clone();
        moved
            .lanes
            .get_mut(format!("{CTX_A}.wal.jsonl").as_str())
            .expect("the lane exists")
            .seq += 1;
        let report = hydrator.retarget(1, generation_root.clone(), moved);
        assert_eq!(report.stale, [CTX_A], "{report:?}");
        assert!(!hydrator.drained(), "a stale family is pending again");

        // A manifest without the family vetoes it, exactly once.
        let report = hydrator.retarget(2, generation_root.clone(), Manifest::default());
        assert_eq!(report.vanished, [CTX_A], "{report:?}");
        assert!(hydrator.drained(), "vetoed counts as settled");
        let report = hydrator.retarget(2, generation_root.clone(), Manifest::default());
        assert!(report.vanished.is_empty(), "vanished reports once");

        // A later manifest carrying it again revives it.
        let report = hydrator.retarget(3, generation_root.clone(), manifest);
        assert_eq!(report.stale, [CTX_A], "{report:?}");
        hydrator.ensure_context(CTX_A).unwrap();
        assert!(hydrator.drained());

        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_virgin_bucket_and_a_conventional_directory_boot_as_before() {
        let empty_bucket = scratch("virgin-bucket");
        let store = local_store(&empty_bucket);
        let target = scratch("virgin-target");
        let plan = prepare(
            &store,
            &StorePath::default(),
            &url_of("virgin"),
            &target,
            false,
        )
        .await
        .unwrap();
        assert!(plan.is_none(), "nothing to hydrate from, nothing to guard");

        // A conventional directory (real data, no cache marker) never
        // hydrates — even when the bucket carries a foreign lineage —
        // though the guard still asks for intent while that lineage's
        // writer may be alive.
        let (bucket, _writer) = shipped_bucket("conventional", true).await;
        let local = scratch("conventional-local");
        std::fs::write(local.join("mine.ctx"), b"local truth").unwrap();
        let plan = prepare(
            &local_store(&bucket),
            &StorePath::default(),
            &url_of("conventional"),
            &local,
            false,
        )
        .await
        .unwrap();
        assert!(
            plan.is_none(),
            "pre-#128 directories keep booting on local truth"
        );
        assert_eq!(
            std::fs::read(local.join("mine.ctx")).unwrap(),
            b"local truth"
        );

        for dir in [empty_bucket, target, bucket, local] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    struct LiveWriter {
        dir: PathBuf,
        bucket: PathBuf,
        state: AppState,
        shipper: Shipper,
    }

    impl LiveWriter {
        async fn shipping_schema_a(tag: &str) -> Self {
            let dir = scratch(&format!("{tag}-writer"));
            let bucket = scratch(&format!("{tag}-bucket"));
            let state = AppState::boot(dir.clone(), 64 * 1024 * 1024, None).unwrap();
            let created =
                state.create_if_absent(CTX_A, "sake", crate::registry::ContextMeta::default());
            assert!(matches!(created, Ok(true)));
            let shipper = Shipper::claim(
                local_store(&bucket),
                StorePath::default(),
                url_of(tag),
                dir.clone(),
                Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
                state.clone(),
                None,
                true,
            )
            .await
            .unwrap();
            let mut writer = Self {
                dir,
                bucket,
                state,
                shipper,
            };
            writer.record("青嶺");
            writer.state.flush_dirty();
            writer.record("高瀬");
            writer.install_schema("A");
            writer.ship().await;
            writer
        }

        fn record(&self, object: &str) {
            assert!(matches!(associate_one(&self.state, object), Ok(Ok(1))));
        }

        fn install_schema(&self, type_name: &str) {
            let schema = crate::schema::install(schema_of_type(type_name)).unwrap();
            assert!(matches!(self.state.put_schema(CTX_A, schema), Some(Ok(_))));
        }

        async fn ship(&mut self) {
            assert!(self.shipper.cycle().await.unwrap());
        }

        async fn manifest(&self) -> Manifest {
            let root = ship::gen_root(&StorePath::default(), 1);
            let store = local_store(&self.bucket);
            let manifest = ship::read_manifest(store.as_ref(), &root).await.unwrap();
            manifest.unwrap()
        }

        async fn ship_but_fail_to_delete(&mut self, suffixes: &[&str]) {
            let undeleted: Vec<_> = suffixes
                .iter()
                .map(|suffix| published_path(&self.bucket, 1, &format!("{CTX_A}{suffix}")))
                .map(|object| (std::fs::read(&object).unwrap(), object))
                .collect();
            self.ship().await;
            for (bytes, object) in undeleted {
                assert!(!object.exists());
                std::fs::create_dir_all(object.parent().unwrap()).unwrap();
                std::fs::write(object, bytes).unwrap();
            }
        }

        fn clean_up(self, target: &FsPath) {
            for dir in [&self.dir, &self.bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn schema_of_type(name: &str) -> crate::schema::SchemaDocument {
        crate::schema::SchemaDocument {
            types: BTreeMap::from([(name.to_string(), crate::schema::TypeDef::default())]),
            ..crate::schema::SchemaDocument::default()
        }
    }

    fn reader_of(
        writer: &LiveWriter,
        manifest: Manifest,
        target: &FsPath,
        policy: LanePolicy,
    ) -> Arc<Hydrator> {
        Arc::new(Hydrator::new(
            local_store(&writer.bucket),
            1,
            ship::gen_root(&StorePath::default(), 1),
            target.to_path_buf(),
            manifest,
            policy,
        ))
    }

    async fn land_shared(hydrator: &Hydrator) {
        hydrator.hydrate_shared().await.unwrap();
        if hydrator.registry_owns_sidecars() {
            mark_hydrating_durably(&hydrator.data_dir, &hydrator.context_stems()).unwrap();
        }
    }

    fn land_all(hydrator: &Arc<Hydrator>, state: &AppState) {
        if hydrator.owns_sidecars() {
            hydrator.ensure_context(CTX_A).unwrap();
            state.replica_refresh(CTX_A);
            return;
        }
        let holders = Arc::strong_count(hydrator);
        state.fill_in_the_background(hydrator);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !hydrator.drained() || Arc::strong_count(hydrator) > holders {
            assert!(Instant::now() < deadline, "the fill never drained");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn installed_type(state: &AppState) -> Result<String, String> {
        let schema = state.schema_of(CTX_A).unwrap()?.unwrap();
        Ok(schema.document().types.keys().next().unwrap().clone())
    }

    fn recorded_objects(state: &AppState) -> Vec<String> {
        let mut objects = state
            .read_context(CTX_A, |context| {
                context
                    .recall("蔵")
                    .into_iter()
                    .map(|found| found.object.to_string())
                    .collect::<Vec<_>>()
            })
            .unwrap();
        objects.sort();
        objects
    }

    #[tokio::test]
    async fn a_schema_replaced_after_the_shared_files_landed_loads_with_its_sidecar() {
        for policy in [LanePolicy::KeepAckedTail, LanePolicy::ShippedExact] {
            let tag = format!("schema-after-shared-{policy:?}");
            let mut writer = LiveWriter::shipping_schema_a(&tag).await;
            let target = scratch(&format!("{tag}-target"));
            let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
            land_shared(&hydrator).await;
            let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
            writer.install_schema("B");
            writer.ship().await;

            land_all(&hydrator, &state);

            assert_eq!(installed_type(&state).as_deref(), Ok("B"), "{policy:?}");
            drop((state, hydrator));
            let restarted = AppState::boot(target.clone(), usize::MAX, None).unwrap();
            assert_eq!(installed_type(&restarted).as_deref(), Ok("B"), "{policy:?}");
            writer.clean_up(&target);
        }
    }

    #[tokio::test]
    async fn an_old_schema_still_in_the_bucket_is_not_combined_with_a_newer_sidecar() {
        for policy in [LanePolicy::KeepAckedTail, LanePolicy::ShippedExact] {
            let tag = format!("schema-undeleted-{policy:?}");
            let mut writer = LiveWriter::shipping_schema_a(&tag).await;
            let target = scratch(&format!("{tag}-target"));
            let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
            writer.install_schema("B");
            writer.ship_but_fail_to_delete(&[".schema.json"]).await;
            land_shared(&hydrator).await;
            let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();

            land_all(&hydrator, &state);

            assert_eq!(installed_type(&state).as_deref(), Ok("B"), "{policy:?}");
            writer.clean_up(&target);
        }
    }

    #[tokio::test]
    async fn an_image_replaced_by_a_flush_lands_with_the_log_that_follows_it() {
        for policy in [LanePolicy::KeepAckedTail, LanePolicy::ShippedExact] {
            let tag = format!("image-and-its-log-{policy:?}");
            let mut writer = LiveWriter::shipping_schema_a(&tag).await;
            let target = scratch(&format!("{tag}-target"));
            let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
            land_shared(&hydrator).await;
            let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
            writer.state.flush_dirty();
            writer.record("白鷹");
            writer.ship().await;

            land_all(&hydrator, &state);

            let written = recorded_objects(&writer.state);
            assert_eq!(written.len(), 3);
            assert_eq!(recorded_objects(&state), written, "{policy:?}");
            writer.clean_up(&target);
        }
    }

    #[tokio::test]
    async fn what_landed_before_the_family_moved_is_replaced_without_a_trace() {
        for policy in [LanePolicy::KeepAckedTail, LanePolicy::ShippedExact] {
            let tag = format!("moved-midway-{policy:?}");
            let mut writer = LiveWriter::shipping_schema_a(&tag).await;
            plant_vectors(&writer.dir);
            writer.ship().await;
            let target = scratch(&format!("{tag}-target"));
            let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
            land_shared(&hydrator).await;
            let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
            for suffix in [".vectors.bin", ".pvectors.bin"] {
                std::fs::remove_file(writer.dir.join(format!("{CTX_A}{suffix}"))).unwrap();
            }
            writer.state.flush_dirty();
            writer.record("白鷹");
            writer.install_schema("B");
            writer
                .ship_but_fail_to_delete(&[".meta.json", ".ctx", ".vectors.bin", ".pvectors.bin"])
                .await;

            land_all(&hydrator, &state);

            assert_eq!(installed_type(&state).as_deref(), Ok("B"), "{policy:?}");
            assert_eq!(recorded_objects(&state), recorded_objects(&writer.state));
            assert!(!target.join(format!("{CTX_A}.vectors.bin")).exists());
            assert!(!target.join(SET_ASIDE_LOGS).exists(), "{policy:?}");
            writer.clean_up(&target);
        }
    }

    #[tokio::test]
    async fn a_rename_and_a_description_shipped_with_the_newer_family_are_served() {
        let mut writer = LiveWriter::shipping_schema_a("moved-meta").await;
        let target = scratch("moved-meta-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        writer.state.rename_context(CTX_A, "shochu").ok().unwrap();
        let described = Some("moved on".to_string());
        let updated = writer.state.update_meta(CTX_A, described, None, None, None);
        updated.unwrap().unwrap();
        writer.install_schema("B");
        writer.ship().await;

        land_all(&hydrator, &state);

        assert_eq!(state.name_of_stem(CTX_A), "shochu");
        let unchanged = state.update_meta(CTX_A, None, None, None, None);
        assert_eq!(unchanged.unwrap().unwrap().description, "moved on");
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_local_edit_survives_a_family_that_moves_while_serving_or_across_a_restart() {
        for restart in [false, true] {
            let tag = format!("moved-under-edit-{restart}");
            let mut writer = LiveWriter::shipping_schema_a(&tag).await;
            let target = scratch(&format!("{tag}-target"));
            let bucket = writer.bucket.clone();
            let boot = async || {
                let store = local_store(&bucket);
                let prepared =
                    prepare(&store, &StorePath::default(), &url_of(&tag), &target, true).await;
                let hydrator = prepared.unwrap().unwrap();
                let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
                (hydrator, state)
            };
            let (hydrator, state) = boot().await;
            let patched = Some("patched".to_string());
            let updated = state.update_meta(CTX_A, patched, None, None, None);
            updated.unwrap().unwrap();
            let (hydrator, state) = if restart {
                drop((hydrator, state));
                writer.install_schema("B");
                writer.ship().await;
                claim_generation(2, &bucket, &target, &tag, Some(1));
                boot().await
            } else {
                writer.install_schema("B");
                writer.ship().await;
                (hydrator, state)
            };

            land_all(&hydrator, &state);

            assert_eq!(installed_type(&state).as_deref(), Ok("B"), "{restart}");
            let kept = state.update_meta(CTX_A, None, None, None, None);
            assert_eq!(kept.unwrap().unwrap().description, "patched", "{restart}");
            writer.clean_up(&target);
        }
    }

    #[tokio::test]
    async fn the_next_poll_refreshes_a_family_a_reader_took_past_the_manifest() {
        let mut writer = LiveWriter::shipping_schema_a("reader-ahead").await;
        let target = scratch("reader-ahead-target");
        let policy = LanePolicy::ShippedExact;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        writer.state.rename_context(CTX_A, "shochu").ok().unwrap();
        writer.install_schema("B");
        writer.ship().await;
        hydrator.ensure_context(CTX_A).unwrap();

        let root = ship::gen_root(&StorePath::default(), 1);
        let first = hydrator.retarget(1, root.clone(), writer.manifest().await);
        assert_eq!(first.stale, [CTX_A]);
        hydrator.ensure_context(CTX_A).unwrap();
        state.replica_refresh(CTX_A);
        assert_eq!(state.name_of_stem(CTX_A), "shochu");

        let second = hydrator.retarget(1, root, writer.manifest().await);
        assert!(second.stale.is_empty());
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_replica_drops_an_old_log_that_the_newer_family_does_not_list() {
        let mut writer = LiveWriter::shipping_schema_a("replica-old-log").await;
        let target = scratch("replica-old-log-target");
        let log = format!("{CTX_A}.wal.jsonl");
        std::fs::copy(writer.dir.join(&log), target.join(&log)).unwrap();
        let policy = LanePolicy::ShippedExact;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        std::fs::remove_file(writer.dir.join(&log)).unwrap();
        writer.install_schema("B");
        writer.ship().await;
        assert!(!writer.manifest().await.lanes.contains_key(&log));

        hydrator.hydrate_shared().await.unwrap();
        hydrator.ensure_context(CTX_A).unwrap();

        assert!(!target.join(&log).exists());
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn an_import_marker_replaced_with_its_family_does_not_stop_the_boot() {
        let mut writer = LiveWriter::shipping_schema_a("moved-import-marker").await;
        let marker = crate::registry::import_marker_path(&writer.dir, CTX_A, "a.md");
        std::fs::write(&marker, b"{\"first\": 1}").unwrap();
        writer.ship().await;
        let target = scratch("moved-import-marker-target");
        let policy = LanePolicy::ShippedExact;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        std::fs::write(&marker, b"{\"second\": 2}").unwrap();
        writer.install_schema("B");
        writer.ship().await;

        hydrator.hydrate_shared().await.unwrap();

        let landed = std::fs::read(target.join(marker.file_name().unwrap())).unwrap();
        assert_eq!(landed, b"{\"second\": 2}");
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn an_edit_of_one_field_keeps_what_the_former_writer_changed_in_the_others() {
        let mut writer = LiveWriter::shipping_schema_a("merged-meta").await;
        let target = scratch("merged-meta-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        let patched = Some("patched".to_string());
        let updated = state.update_meta(CTX_A, patched, None, None, None);
        updated.unwrap().unwrap();
        writer.state.rename_context(CTX_A, "shochu").ok().unwrap();
        let elsewhere = Some("elsewhere".to_string());
        let updated = writer
            .state
            .update_meta(CTX_A, elsewhere, None, Some(0.5), None);
        updated.unwrap().unwrap();
        writer.install_schema("B");
        writer.ship().await;

        land_all(&hydrator, &state);

        assert_eq!(installed_type(&state).as_deref(), Ok("B"));
        assert_eq!(state.name_of_stem(CTX_A), "shochu");
        let served = state.update_meta(CTX_A, None, None, None, None);
        let served = served.unwrap().unwrap();
        assert_eq!(served.description, "patched");
        assert_eq!(served.dice_floor, Some(0.5));
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_second_move_is_merged_against_the_first() {
        let mut writer = LiveWriter::shipping_schema_a("moved-twice").await;
        let target = scratch("moved-twice-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        let patched = Some("patched".to_string());
        let updated = state.update_meta(CTX_A, patched, None, None, None);
        updated.unwrap().unwrap();

        for (name, type_name) in [("shochu", "B"), ("awamori", "C")] {
            writer.state.rename_context(CTX_A, name).ok().unwrap();
            writer.install_schema(type_name);
            writer.ship().await;
            assert!(hydrator.ensure_context(CTX_A).is_err());
            assert!(hydrator.awaits_the_registry(CTX_A));
            state.reread_moved_sidecar(CTX_A).unwrap();
            assert_eq!(state.name_of_stem(CTX_A), name);
        }

        assert_eq!(installed_type(&state).as_deref(), Ok("C"));
        let served = state.update_meta(CTX_A, None, None, None, None);
        assert_eq!(served.unwrap().unwrap().description, "patched");
        state.reread_moved_sidecar(CTX_A).unwrap();
        assert_eq!(recorded_objects(&state), recorded_objects(&writer.state));
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_downloaded_log_is_cut_to_a_shorter_one_that_replaces_it() {
        let mut writer = LiveWriter::shipping_schema_a("shorter-log").await;
        writer.record("白鷹");
        writer.ship().await;
        let target = scratch("shorter-log-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        let lane = format!("{CTX_A}.wal.jsonl");
        let root = ship::gen_root(&StorePath::default(), 1);
        let longer = writer.manifest().await.lanes[&lane];
        let fetched = hydrator.fetch_lane_if_stale(&root, &lane, longer).await;
        assert!(fetched.unwrap());
        let whole = std::fs::read(target.join(&lane)).unwrap();
        let first_line = whole.iter().position(|&byte| byte == b'\n').unwrap() + 1;
        let shorter = ManifestLane {
            len: first_line as u64,
            crc: crate::crc32c::crc32c(&whole[..first_line]),
            ..longer
        };

        hydrator
            .fetch_lane_if_stale(&root, &lane, shorter)
            .await
            .unwrap();

        let landed = std::fs::read(target.join(&lane)).unwrap();
        assert_eq!(landed, whole[..first_line]);
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_first_schema_that_came_with_the_newer_family_is_reported() {
        for policy in [LanePolicy::KeepAckedTail, LanePolicy::ShippedExact] {
            let tag = format!("first-schema-{policy:?}");
            let mut writer = LiveWriter::shipping_schema_a(&tag).await;
            let sidecar = crate::registry::meta_path(&writer.dir, CTX_A);
            let mut without_schema: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
            let digest = without_schema["schema_digest"].take();
            std::fs::write(&sidecar, without_schema.to_string()).unwrap();
            let schema = writer.dir.join(format!("{CTX_A}.schema.json"));
            let installed = std::fs::read(&schema).unwrap();
            std::fs::remove_file(&schema).unwrap();
            writer.ship().await;
            let target = scratch(&format!("{tag}-target"));
            let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
            land_shared(&hydrator).await;
            let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
            without_schema["schema_digest"] = digest;
            std::fs::write(&sidecar, without_schema.to_string()).unwrap();
            std::fs::write(&schema, installed).unwrap();
            writer.record("白鷹");
            writer.state.flush_dirty();
            writer.ship().await;
            if hydrator.owns_sidecars() {
                assert!(matches!(state.schema_of(CTX_A), Some(Ok(None))));
                assert!(state.read_context(CTX_A, |_| ()).is_err());
            }
            land_all(&hydrator, &state);

            assert_eq!(installed_type(&state).as_deref(), Ok("A"), "{policy:?}");
            writer.clean_up(&target);
        }
    }

    #[tokio::test]
    async fn an_install_cut_off_before_the_marker_was_settled_leaves_no_false_edits() {
        let mut writer = LiveWriter::shipping_schema_a("cut-off-install").await;
        let target = scratch("cut-off-install-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        let marker = hydrating_marker_path(&target, CTX_A);
        let mut cut_off = recorded_sidecar(&target, CTX_A).flatten().unwrap();
        writer.state.rename_context(CTX_A, "shochu").ok().unwrap();
        writer.install_schema("B");
        writer.ship().await;
        hydrator.ensure_context(CTX_A).unwrap_err();
        state.reread_moved_sidecar(CTX_A).unwrap();
        let on_disk = recorded_sidecar(&target, CTX_A).flatten().unwrap().content;
        let never_written = meta_json(CTX_A, "never written", "");
        cut_off.replacements = vec![on_disk.unwrap(), never_written];
        std::fs::write(&marker, serde_json::to_vec(&Some(cut_off)).unwrap()).unwrap();
        writer.state.rename_context(CTX_A, "awamori").ok().unwrap();
        writer.install_schema("C");
        writer.ship().await;
        hydrator.ensure_context(CTX_A).unwrap_err();

        state.reread_moved_sidecar(CTX_A).unwrap();

        assert_eq!(state.name_of_stem(CTX_A), "awamori");
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_replica_still_loads_while_a_newer_sidecar_waits_for_its_family() {
        let writer = LiveWriter::shipping_schema_a("sidecar-first").await;
        let target = scratch("sidecar-first-target");
        let policy = LanePolicy::ShippedExact;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        hydrator.ensure_context(CTX_A).unwrap();
        writer.install_schema("B");
        let sidecar = crate::registry::meta_path(&writer.dir, CTX_A);
        std::fs::copy(&sidecar, crate::registry::meta_path(&target, CTX_A)).unwrap();

        assert_eq!(installed_type(&state).as_deref(), Ok("A"));
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn vectors_asked_for_while_a_family_waits_are_retried_at_once() {
        let mut writer = LiveWriter::shipping_schema_a("vectors-while-waiting").await;
        plant_vectors(&writer.dir);
        writer.ship().await;
        let target = scratch("vectors-while-waiting-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        writer.install_schema("B");
        writer.ship().await;
        let waiting = state.embeddings_status(CTX_A).unwrap();
        assert!(waiting.glosses.is_none() && waiting.passages.is_none());

        hydrator.inner.lock().moved_under_the_registry.clear();

        let status = state.embeddings_status(CTX_A).unwrap();
        assert_eq!(status.glosses.map(|stored| stored.concepts), Some(1));
        assert_eq!(status.passages.map(|stored| stored.rows), Some(1));
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_sidecar_that_cannot_be_taken_over_is_named_in_the_log() {
        let mut writer = LiveWriter::shipping_schema_a("unreadable-takeover").await;
        let target = scratch("unreadable-takeover-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        writer.install_schema("B");
        writer.ship().await;
        hydrator.ensure_context(CTX_A).unwrap_err();
        let sidecar = published_path(&writer.bucket, 1, &sidecar_name(CTX_A));
        std::fs::write(sidecar, b"rotten").unwrap();

        let logs = crate::registry::test_support::capture_logs(tracing::Level::WARN);
        let error = state.reread_moved_sidecar(CTX_A).unwrap_err();

        let logged = logs.text();
        assert!(logged.contains(CTX_A), "{logged}");
        assert!(logged.contains(&error.to_string()), "{logged}");
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_family_lands_although_the_writer_ships_on_during_its_longest_download() {
        let mut writer = LiveWriter::shipping_schema_a("long-download").await;
        let image = format!("{CTX_A}.ctx");
        let long = vec![7; 256 * 1024];
        std::fs::write(writer.dir.join(&image), &long).unwrap();
        writer.ship().await;
        let bucket = writer.bucket.clone();
        let ships_on = move || {
            for object in walk_files(&bucket) {
                let path = object.to_string_lossy();
                if path.contains("/files/") && !path.contains(".ctx") {
                    std::fs::remove_file(&object).unwrap();
                }
            }
            Ok(())
        };
        let store = InterruptedStore {
            inner: local_store(&writer.bucket),
            at: published_key(&writer.bucket, 1, &image),
            interruption: Arc::new(Mutex::new(Some(Box::new(ships_on)))),
        };
        let target = scratch("long-download-target");
        let hydrator = Hydrator::new(
            Arc::new(store),
            1,
            ship::gen_root(&StorePath::default(), 1),
            target.clone(),
            writer.manifest().await,
            LanePolicy::ShippedExact,
        );

        hydrator.ensure_context(CTX_A).unwrap();

        assert_eq!(std::fs::read(target.join(&image)).unwrap(), long);
        writer.clean_up(&target);
    }

    #[test]
    fn the_logs_land_after_every_snapshot_and_the_longest_file_last_before_them() {
        let extent = |len| ManifestFile {
            len,
            ..ManifestFile::default()
        };
        let order_of = |image, passages| {
            let sig = FamilySig {
                files: BTreeMap::from([
                    ("s.ctx".to_string(), extent(image)),
                    ("s.passages.bin".to_string(), extent(passages)),
                    ("s.schema.json".to_string(), extent(5)),
                ]),
                lanes: BTreeMap::new(),
            };
            let mut order = sig.names_with_the_logs_last("s");
            order.retain(|name| sig.files.contains_key(name) || name.ends_with(".wal.jsonl"));
            order.join(" ")
        };
        let logs = "s.passages.wal.jsonl s.wal.jsonl";

        let long_image = format!("s.schema.json s.passages.bin s.ctx {logs}");
        assert_eq!(order_of(90, 50), long_image);
        let long_passages = format!("s.schema.json s.ctx s.passages.bin {logs}");
        assert_eq!(order_of(50, 90), long_passages);
    }

    #[tokio::test]
    async fn requests_fetch_nothing_for_a_family_that_waits_for_the_take_over() {
        let mut writer = LiveWriter::shipping_schema_a("waiting-in-an-outage").await;
        let target = scratch("waiting-in-an-outage-target");
        let gets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store = CountingGetStore {
            inner: local_store(&writer.bucket),
            gets: Arc::clone(&gets),
        };
        let hydrator = Arc::new(Hydrator::new(
            Arc::new(store),
            1,
            ship::gen_root(&StorePath::default(), 1),
            target.clone(),
            writer.manifest().await,
            LanePolicy::KeepAckedTail,
        ));
        land_shared(&hydrator).await;
        let quota = crate::registry::ContextQuota {
            storage_bytes: Some(1),
            cache_bytes: None,
        };
        let options = crate::registry::BootOptions {
            hydrator: Some(Arc::clone(&hydrator)),
            context_quotas: HashMap::from([(CTX_A.to_string(), quota)]),
            ..crate::registry::BootOptions::default()
        };
        let state = AppState::boot_with(target.clone(), usize::MAX, None, options).unwrap();
        writer.install_schema("B");
        writer.ship().await;
        hydrator.ensure_context(CTX_A).unwrap_err();
        let before = gets.load(std::sync::atomic::Ordering::Relaxed);

        for _ in 0..3 {
            assert!(matches!(state.schema_of(CTX_A), Some(Err(_))));
            let _ = state.storage_quota_refusal(CTX_A);
            assert!(!matches!(associate_one(&state, "花"), Ok(Ok(_))));
            state.embeddings_status(CTX_A).unwrap();
        }

        assert_eq!(gets.load(std::sync::atomic::Ordering::Relaxed), before);
        land_all(&hydrator, &state);
        assert_eq!(installed_type(&state).as_deref(), Ok("B"));
        let (used, _) = state.storage_quota_refusal(CTX_A).unwrap();
        assert_eq!(used, family_bytes(&target));
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_pending_context_without_a_schema_says_so_during_an_outage() {
        let tag = "schema-free-outage";
        let (bucket, _writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        let hydrator = prepared(&bucket, &target, tag).await.unwrap();
        let state = boot_hydrating(&target, hydrator).unwrap();
        std::fs::remove_dir_all(&bucket).unwrap();

        assert!(matches!(state.schema_of(CTX_A), Some(Ok(None))));
        let _ = std::fs::remove_dir_all(target);
    }

    #[tokio::test]
    async fn a_log_that_the_newer_family_has_no_place_for_is_not_replayed() {
        let mut writer = LiveWriter::shipping_schema_a("log-without-successor").await;
        let passages = writer.state.store_passages(CTX_A, one_passage("古い。"));
        assert!(matches!(passages, Some(Ok(_))));
        writer.ship().await;
        let target = scratch("log-without-successor-target");
        let log = format!("{CTX_A}.passages.wal.jsonl");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        std::fs::copy(writer.dir.join(&log), target.join(&log)).unwrap();
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        for file in [log.clone(), format!("{CTX_A}.passages.bin")] {
            let _ = std::fs::remove_file(writer.dir.join(file));
        }
        writer.install_schema("B");
        writer.ship().await;
        assert!(!writer.manifest().await.lanes.contains_key(&log));

        land_all(&hydrator, &state);

        assert!(!target.join(&log).exists());
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_strict_schema_that_comes_with_the_newer_family_judges_the_next_write() {
        let mut writer = LiveWriter::shipping_schema_a("judged-by-the-newer").await;
        let sidecar = crate::registry::meta_path(&writer.dir, CTX_A);
        let with_schema = std::fs::read(&sidecar).unwrap();
        let mut without: serde_json::Value = serde_json::from_slice(&with_schema).unwrap();
        without["schema_digest"].take();
        std::fs::write(&sidecar, without.to_string()).unwrap();
        let schema = writer.dir.join(format!("{CTX_A}.schema.json"));
        let installed = std::fs::read(&schema).unwrap();
        std::fs::remove_file(&schema).unwrap();
        writer.ship().await;
        let target = scratch("judged-by-the-newer-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        std::fs::write(&sidecar, with_schema).unwrap();
        std::fs::write(&schema, installed).unwrap();
        writer.record("白鷹");
        writer.state.flush_dirty();
        writer.ship().await;

        assert!(matches!(state.schema_of(CTX_A), Some(Ok(None))));
        assert!(matches!(state.schema_to_judge_by(CTX_A), Some(Err(_))));
        state.reread_moved_sidecar(CTX_A).unwrap();
        assert!(matches!(state.schema_to_judge_by(CTX_A), Some(Ok(Some(_)))));
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_family_that_keeps_failing_does_not_hold_up_one_that_moved() {
        let mut writer = LiveWriter::shipping_schema_a("moved-beside-a-failure").await;
        let created =
            writer
                .state
                .create_if_absent(CTX_B, "beer", crate::registry::ContextMeta::default());
        assert!(matches!(created, Ok(true)));
        writer.ship().await;
        let target = scratch("moved-beside-a-failure-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        let hold = |stem: &str, state: StemState| {
            hydrator.inner.lock().states.insert(stem.to_string(), state)
        };
        hold(CTX_A, StemState::InFlight);
        let image = published_path(&writer.bucket, 1, &format!("{CTX_B}.ctx"));
        std::fs::write(image, b"rotten").unwrap();
        state.fill_in_the_background(&hydrator);
        std::thread::sleep(Duration::from_millis(1_500));
        writer.install_schema("B");
        writer.ship().await;
        hold(CTX_A, StemState::Pending);
        hydrator.settled.notify_all();

        let deadline = Instant::now() + Duration::from_secs(15);
        while !hydrator.is_settled(CTX_A) {
            assert!(Instant::now() < deadline, "held up by the other family");
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(!hydrator.is_settled(CTX_B));
        assert_eq!(installed_type(&state).as_deref(), Ok("B"));
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_local_tail_is_set_aside_when_the_log_it_followed_was_emptied() {
        let mut writer = LiveWriter::shipping_schema_a("emptied-log").await;
        let log = format!("{CTX_A}.wal.jsonl");
        let target = scratch("emptied-log-target");
        std::fs::copy(writer.dir.join(&log), target.join(&log)).unwrap();
        wal::append_batch(&target.join(&log), 900, &[associate("tail")]).unwrap();
        let mut manifest = writer.manifest().await;
        writer.state.flush_dirty();
        writer.install_schema("B");
        writer.ship().await;
        let newer = writer.manifest().await;
        assert!(newer.lanes.get(&log).is_none_or(|lane| lane.len == 0));
        let image = format!("{CTX_A}.ctx");
        manifest.files.insert(image.clone(), newer.files[&image]);
        let hydrator = reader_of(&writer, manifest, &target, LanePolicy::KeepAckedTail);
        land_shared(&hydrator).await;
        std::fs::copy(writer.dir.join(&image), target.join(&image)).unwrap();
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();

        land_all(&hydrator, &state);

        assert_eq!(recorded_objects(&state), recorded_objects(&writer.state));
        assert!(target.join(SET_ASIDE_LOGS).exists());
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_local_tail_follows_its_context_only_while_the_snapshot_below_it_stays() {
        for (case, lane, tail_seq, snapshot_moves, kept) in [
            ("graph", Lane::Graph, Some(900), false, true),
            ("passages", Lane::Passages, Some(900), false, true),
            ("graph-moved", Lane::Graph, Some(900), true, false),
            ("empty-moved", Lane::Graph, None, true, true),
        ] {
            let tag = format!("tail-under-a-move-{case}");
            let mut writer = LiveWriter::shipping_schema_a(&tag).await;
            writer.state.flush_dirty();
            writer.ship().await;
            let manifest = writer.manifest().await;
            assert_eq!(shipped_log_len(&manifest, &lane.log()), Some(0));
            let target = scratch(&format!("{tag}-target"));
            let image = Lane::Graph.snapshot();
            std::fs::copy(writer.dir.join(&image), target.join(&image)).unwrap();
            let log = target.join(lane.log());
            match tail_seq {
                Some(seq) => drop(wal::append_batch(&log, seq, &[associate("tail")]).unwrap()),
                None => std::fs::write(&log, b"").unwrap(),
            }
            let tail = std::fs::read(&log).unwrap();
            let hydrator = reader_of(&writer, manifest, &target, LanePolicy::KeepAckedTail);
            land_shared(&hydrator).await;
            let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
            if snapshot_moves {
                writer.record("新顔");
                writer.state.flush_dirty();
            }
            writer.install_schema("B");
            writer.ship().await;

            land_all(&hydrator, &state);

            assert_tail(&target, lane, &tail, kept, case);
            let shipped = std::fs::read(writer.dir.join(&image)).unwrap();
            assert_eq!(std::fs::read(target.join(&image)).unwrap(), shipped);
            writer.clean_up(&target);
        }
    }

    #[tokio::test]
    async fn a_pinned_context_that_moved_is_loaded_before_the_boot_returns() {
        let mut writer = LiveWriter::shipping_schema_a("moved-pinned").await;
        let pinned = writer
            .state
            .update_meta(CTX_A, None, Some(true), None, None);
        pinned.unwrap().unwrap();
        writer.ship().await;
        let target = scratch("moved-pinned-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        writer.install_schema("B");
        writer.ship().await;

        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();

        assert!(crate::registry::test_support::loaded_map(&state)["sake"]);
        assert_eq!(installed_type(&state).as_deref(), Ok("B"));
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn the_next_poll_refreshes_a_family_that_moved_while_its_sidecar_was_replaced() {
        let mut writer = LiveWriter::shipping_schema_a("sidecar-ahead").await;
        let target = scratch("sidecar-ahead-target");
        let policy = LanePolicy::ShippedExact;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        land_all(&hydrator, &state);
        std::fs::remove_file(crate::registry::meta_path(&target, CTX_A)).unwrap();
        writer.install_schema("B");
        writer.ship().await;
        hydrator.hydrate_shared().await.unwrap();
        hydrator.ensure_context(CTX_A).unwrap();

        let root = ship::gen_root(&StorePath::default(), 1);
        for stem in hydrator.retarget(1, root, writer.manifest().await).stale {
            hydrator.ensure_context(&stem).unwrap();
            state.replica_refresh(&stem);
        }

        assert_eq!(installed_type(&state).as_deref(), Ok("B"));
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_pinned_context_that_failed_to_preload_is_loaded_once_all_have_landed() {
        let mut writer = LiveWriter::shipping_schema_a("pinned-outage").await;
        let pinned = writer
            .state
            .update_meta(CTX_A, None, Some(true), None, None);
        pinned.unwrap().unwrap();
        writer.ship().await;
        let target = scratch("pinned-outage-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        let out_of_reach = scratch("pinned-outage-away").join("bucket");
        std::fs::rename(&writer.bucket, &out_of_reach).unwrap();
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        std::fs::rename(&out_of_reach, &writer.bucket).unwrap();
        hydrator.ensure_context(CTX_A).unwrap();
        assert!(!crate::registry::test_support::loaded_map(&state)["sake"]);

        land_all(&hydrator, &state);

        assert!(crate::registry::test_support::loaded_map(&state)["sake"]);
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_first_passage_log_is_set_aside_when_the_context_was_recreated_meanwhile() {
        let mut writer = LiveWriter::shipping_schema_a("recreated-meanwhile").await;
        let log = Lane::Passages.log();
        let target = scratch("recreated-meanwhile-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        std::fs::write(target.join(&log), b"never shipped").unwrap();
        land_shared(&hydrator).await;
        let state = boot_hydrating(&target, Arc::clone(&hydrator)).unwrap();
        assert!(target.join(&log).exists());
        assert!(matches!(writer.state.delete(CTX_A), Some(Ok(()))));
        let meta = crate::registry::ContextMeta::default();
        let recreated = writer.state.create_if_absent(CTX_A, "sake", meta);
        assert!(matches!(recreated, Ok(true)));
        writer.ship().await;

        land_all(&hydrator, &state);

        assert!(!target.join(&log).exists());
        let kept = std::fs::read_dir(target.join(SET_ASIDE_LOGS)).unwrap();
        let kept: Vec<_> = kept
            .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
            .collect();
        assert!(kept.contains(&b"never shipped".to_vec()));
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_take_over_touches_no_file_before_it_is_installed() {
        let mut writer = LiveWriter::shipping_schema_a("untouched-files").await;
        let log = format!("{CTX_A}.wal.jsonl");
        let target = scratch("untouched-files-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        writer.install_schema("B");
        writer.ship().await;
        hydrator.ensure_context(CTX_A).unwrap_err();
        assert!(hydrator.awaits_the_registry(CTX_A));
        std::fs::write(target.join(&log), b"of a recreated context").unwrap();
        writer.state.flush_dirty();
        writer.install_schema("C");
        writer.ship().await;

        let install = hydrator.fetch_moved_sidecar(CTX_A).unwrap();

        assert!(target.join(&log).exists());
        install().unwrap();
        assert!(!target.join(&log).exists());
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_panic_in_the_shared_pass_leaves_no_context_in_flight() {
        let writer = LiveWriter::shipping_schema_a("shared-panic").await;
        let store = InterruptedStore {
            inner: local_store(&writer.bucket),
            at: published_key(&writer.bucket, 1, &sidecar_name(CTX_A)),
            interruption: Arc::new(Mutex::new(Some(Box::new(|| panic!("in the store"))))),
        };
        let target = scratch("shared-panic-target");
        let hydrator = Hydrator::new(
            Arc::new(store),
            1,
            ship::gen_root(&StorePath::default(), 1),
            target.clone(),
            writer.manifest().await,
            LanePolicy::ShippedExact,
        );

        let error = hydrator.hydrate_shared().await.unwrap_err();

        assert!(error.to_string().contains("panicked"), "{error}");
        hydrator.ensure_context(CTX_A).unwrap();
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_replica_keeps_its_log_until_the_snapshot_that_replaces_it_has_landed() {
        let mut writer = LiveWriter::shipping_schema_a("log-kept").await;
        let manifest = writer.manifest().await;
        let target = scratch("log-kept-target");
        let (image, log) = (format!("{CTX_A}.ctx"), format!("{CTX_A}.wal.jsonl"));
        for name in [&image, &log] {
            std::fs::copy(writer.dir.join(name), target.join(name)).unwrap();
        }
        let before = std::fs::read(target.join(&log)).unwrap();
        writer.state.flush_dirty();
        writer.install_schema("B");
        writer.ship().await;
        let store = InterruptedStore {
            inner: local_store(&writer.bucket),
            at: published_key(&writer.bucket, 1, &image),
            interruption: Arc::new(Mutex::new(Some(Box::new(|| {
                Err(object_store::Error::Generic {
                    store: "test",
                    source: "outage".into(),
                })
            })))),
        };
        let hydrator = Hydrator::new(
            Arc::new(store),
            1,
            ship::gen_root(&StorePath::default(), 1),
            target.clone(),
            manifest,
            LanePolicy::ShippedExact,
        );

        hydrator.ensure_context(CTX_A).unwrap_err();
        assert_eq!(std::fs::read(target.join(&log)).unwrap(), before);

        hydrator.ensure_context(CTX_A).unwrap();
        let shipped = std::fs::read(writer.dir.join(&image)).unwrap();
        assert_eq!(std::fs::read(target.join(&image)).unwrap(), shipped);
        assert!(
            std::fs::read(target.join(&log))
                .unwrap_or_default()
                .is_empty()
        );
        assert!(!target.join(SET_ASIDE_LOGS).exists());
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn an_emptied_directory_of_another_buckets_writer_claims_before_it_serves() {
        let tag = "another-buckets-writer";
        let bucket = scratch(&format!("{tag}-bucket"));
        std::fs::create_dir(bucket.join("fence")).unwrap();
        let target = scratch(&format!("{tag}-target"));
        claim_generation(1, &bucket, &target, "the-other-bucket", None);

        let (_, claimed) = claimed_at_boot(&local_store(&bucket), &target, tag, true)
            .await
            .unwrap();

        assert_eq!(claimed, Some(2));
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_directory_that_never_hydrated_does_not_serve_on_a_claim_it_cannot_verify() {
        for older_claim in [None, Some(1)] {
            let tag = format!("unverified-{older_claim:?}");
            let bucket = scratch(&format!("{tag}-bucket"));
            std::fs::create_dir(bucket.join("fence")).unwrap();
            let target = scratch(&format!("{tag}-target"));
            let next = match older_claim {
                Some(claimed) => {
                    claim_generation(claimed, &bucket, &target, &tag, None);
                    claimed_by_another_writer(&bucket, claimed + 1);
                    claimed + 2
                }
                None => {
                    let (store, root) = (local_store(&bucket), StorePath::default());
                    prepare_replica(&store, &root, &url_of(&tag), &target)
                        .await
                        .unwrap();
                    1
                }
            };
            let complete = ship::complete_key(&ship::gen_root(&StorePath::default(), next));
            let store = interrupted_at(&bucket, complete, || {
                Err(object_store::Error::Generic {
                    store: "test",
                    source: "the lookup failed".into(),
                })
            });

            let error = claimed_at_boot(&store, &target, &tag, true)
                .await
                .unwrap_err();

            assert!(error.to_string().contains("the lookup failed"), "{error}");
            assert!(!recorded(&target).has_served_unclaimed(&url_of(&tag)));
            for dir in [bucket, target] {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn a_former_writers_log_is_judged_by_what_it_shipped_not_by_the_claim_of_this_boot() {
        let tag = "judged-by-own-shipment";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        let base = Some(("base", 3));
        for generation in [1, 2] {
            lay_flushed_generation(&bucket, generation, Lane::Graph, base);
            unlist_log(&bucket, generation, Lane::Graph);
        }
        let tail = lay_former_writer(&bucket, &target, tag, Lane::Graph, base, 4);
        let kept_bid = ship::ReplicationRecord {
            pending_claim: Some(ship::PendingClaim {
                url: url_of(tag),
                id: "kept".to_string(),
                first_bid: 2,
                before_serving: false,
            }),
            ..recorded(&target)
        };
        ship::write_replication_record(&target, &kept_bid).unwrap();
        let finish_first = unfinish_baseline(&bucket, 1);
        let finish_second = unfinish_baseline(&bucket, 2);
        let store = interrupting_claim(&bucket, 3, || {
            finish_first()?;
            finish_second()
        });

        let (hydrator, claimed) = claimed_at_boot(&store, &target, tag, true).await.unwrap();

        assert_eq!(claimed, Some(3));
        assert_eq!(recorded(&target).claim_id.as_deref(), Some("kept"));
        hydrator.unwrap().ensure_context(CTX_A).unwrap();
        assert_tail(&target, Lane::Graph, &tail, true, tag);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_claim_that_landed_before_this_boot_does_not_stand_in_for_a_failed_one() {
        let tag = "earlier-claim";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        cut_off_bid(2, &bucket, &target, tag, true);
        let store = unwritable_fence(&bucket, 3);

        let claimed =
            claim_before_serving(&store, &StorePath::default(), &url_of(tag), &target, true).await;

        assert!(claimed.is_err(), "{:?}", claimed.unwrap());
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_take_over_that_replaced_unshipped_writes_no_longer_records_them() {
        let tag = "replaced-writes";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        prepared(&bucket, &target, tag).await.unwrap();
        ship_generation_2(&bucket, &writer, tag).await;
        cut_off_claim(3, &bucket, &target, tag);
        assert!(recorded(&target).has_served_unclaimed(&url_of(tag)));
        let (store, root) = (local_store(&bucket), StorePath::default());

        let hydrator = prepare(&store, &root, &url_of(tag), &target, true).await;

        assert_eq!(hydrator.unwrap().unwrap().generation(), Some(2));
        assert!(!recorded(&target).has_served_unclaimed(&url_of(tag)));
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_unrecorded_claim_that_shipped_past_another_writer_keeps_local_work() {
        let tag = "own-newest-shipment";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let target = scratch(&format!("{tag}-target"));
        let hydrator = prepared(&bucket, &target, tag).await.unwrap();
        hydrator.ensure_context(CTX_A).unwrap();
        for _ in [2, 3] {
            ship_generation_2(&bucket, &writer, tag).await;
        }
        assert_eq!(newest_fence_in(&bucket), 3);
        cut_off_claim(3, &bucket, &target, tag);
        let created = target.join("created-since.ctx");
        std::fs::write(&created, b"local only").unwrap();

        assert!(prepared(&bucket, &target, tag).await.is_none());

        assert_eq!(std::fs::read(&created).unwrap(), b"local only");
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn only_a_record_of_another_bucket_is_named_in_the_log() {
        for (recorded, warns) in [("mem://other", true), ("mem://this", false), ("", false)] {
            let logs = crate::registry::test_support::capture_logs(tracing::Level::WARN);
            let record = ship::ReplicationRecord {
                url: recorded.to_string(),
                ..ship::ReplicationRecord::of_no_bucket()
            };

            assert_eq!(
                speaks_about(&record, "mem://this"),
                recorded == "mem://this"
            );

            let logged = logs.text();
            assert_eq!(
                logged.contains("names a different bucket"),
                warns,
                "{recorded:?}: {logged}"
            );
        }
    }

    #[test]
    fn only_a_missing_file_counts_as_already_removed() {
        let dir = scratch("remove-if-present");
        assert!(!remove_if_present(&dir.join("missing")).unwrap());
        let undeletable = dir.join("a-directory");
        std::fs::create_dir(&undeletable).unwrap();

        remove_if_present(&undeletable).unwrap_err();

        assert!(undeletable.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_family_that_moved_says_what_it_waits_for() {
        let mut writer = LiveWriter::shipping_schema_a("moved-message").await;
        let target = scratch("moved-message-target");
        let manifest = writer.manifest().await;
        let sidecar = manifest.files[&sidecar_name(CTX_A)];
        let hydrator = reader_of(&writer, manifest, &target, LanePolicy::KeepAckedTail);
        land_shared(&hydrator).await;
        writer.install_schema("B");
        writer.ship().await;
        std::fs::remove_file(crate::registry::meta_path(&target, CTX_A)).unwrap();
        let root = ship::gen_root(&StorePath::default(), 1);

        let fetched = hydrator
            .fetch_published_if_stale(&root, &sidecar_name(CTX_A), sidecar)
            .await;
        let waiting = hydrator.ensure_context(CTX_A);

        for error in [fetched.unwrap_err(), waiting.unwrap_err()] {
            assert!(error.to_string().contains("newer files"), "{error}");
        }
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn the_shared_pass_reopens_a_landed_family_only_when_it_moved() {
        let mut writer = LiveWriter::shipping_schema_a("shared-pass-again").await;
        let target = scratch("shared-pass-again-target");
        let policy = LanePolicy::ShippedExact;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        hydrator.hydrate_shared().await.unwrap();
        hydrator.ensure_context(CTX_A).unwrap();

        hydrator.hydrate_shared().await.unwrap();
        assert!(hydrator.drained());

        writer.install_schema("B");
        writer.ship().await;
        std::fs::remove_file(crate::registry::meta_path(&target, CTX_A)).unwrap();
        hydrator.hydrate_shared().await.unwrap();
        assert!(!hydrator.drained());
        hydrator.ensure_context(CTX_A).unwrap();
        let schema = format!("{CTX_A}.schema.json");
        assert_eq!(
            std::fs::read(target.join(&schema)).unwrap(),
            std::fs::read(writer.dir.join(&schema)).unwrap()
        );
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_moved_sidecar_the_store_refuses_is_asked_for_once() {
        let (bucket, writer) = shipped_bucket("refused-sidecar", false).await;
        let root = ship::gen_root(&StorePath::default(), 1);
        let manifest = ship::read_manifest(local_store(&bucket).as_ref(), &root).await;
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store = PermanentGetFailStore {
            inner: local_store(&bucket),
            fails_on: published_key(&bucket, 1, &sidecar_name(CTX_A)),
            attempts: Arc::clone(&attempts),
        };
        let target = scratch("refused-sidecar-target");
        let hydrator = Hydrator::new(
            Arc::new(store),
            1,
            root,
            target.clone(),
            manifest.unwrap().unwrap(),
            LanePolicy::KeepAckedTail,
        );

        assert!(hydrator.fetch_moved_sidecar(CTX_A).is_err());

        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_moved_sidecar_is_recorded_before_it_replaces_the_local_one() {
        let mut writer = LiveWriter::shipping_schema_a("recorded-first").await;
        let target = scratch("recorded-first-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        land_shared(&hydrator).await;
        writer.install_schema("B");
        writer.ship().await;
        hydrator.ensure_context(CTX_A).unwrap_err();
        let sidecar = crate::registry::meta_path(&target, CTX_A);
        std::fs::remove_file(&sidecar).unwrap();
        std::fs::create_dir(&sidecar).unwrap();

        let install = hydrator.fetch_moved_sidecar(CTX_A).unwrap();
        install().expect_err("the local sidecar cannot be replaced");

        let shipped = crate::registry::meta_path(&writer.dir, CTX_A);
        let recorded = recorded_sidecar(&target, CTX_A).flatten().unwrap();
        assert_eq!(
            recorded.replacements,
            [std::fs::read_to_string(shipped).unwrap()]
        );
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn only_a_writers_family_that_has_not_landed_may_still_move() {
        let writer = LiveWriter::shipping_schema_a("may-still-move").await;
        for (policy, may_move) in [
            (LanePolicy::KeepAckedTail, true),
            (LanePolicy::ShippedExact, false),
        ] {
            let target = scratch(&format!("may-still-move-{policy:?}"));
            let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
            land_shared(&hydrator).await;
            assert_eq!(hydrator.may_still_move(CTX_A), may_move, "{policy:?}");
            hydrator.ensure_context(CTX_A).unwrap();
            assert!(!hydrator.may_still_move(CTX_A), "{policy:?}");
            let _ = std::fs::remove_dir_all(&target);
        }
        writer.clean_up(&scratch("may-still-move"));
    }

    fn hydrator_of_an_empty_lineage(target: &FsPath) -> Hydrator {
        Hydrator::new(
            local_store(target),
            1,
            StorePath::default(),
            target.to_path_buf(),
            Manifest::default(),
            LanePolicy::ShippedExact,
        )
    }

    #[tokio::test]
    async fn the_shared_pass_goes_on_when_files_vanish_while_it_lists_them() {
        let target = scratch("vanishing-files");
        for index in 0..300 {
            std::fs::write(target.join(format!("{index:03}.group")), b"").unwrap();
        }
        let mut listed: Vec<_> = std::fs::read_dir(&target)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        let hydrator = hydrator_of_an_empty_lineage(&target);

        let deleting = std::thread::spawn(move || {
            while let Some(path) = listed.pop() {
                let _ = std::fs::remove_file(path);
            }
        });
        let report = hydrator.hydrate_shared().await;
        deleting.join().unwrap();

        report.unwrap();
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&target);
    }

    #[tokio::test]
    async fn the_shared_pass_refuses_a_file_it_cannot_inspect() {
        use std::os::unix::fs::PermissionsExt as _;
        let target = scratch("uninspectable-files");
        let relic = target.join("relic.group");
        std::fs::write(&relic, b"").unwrap();
        let hydrator = hydrator_of_an_empty_lineage(&target);
        let set_mode = |mode| {
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        set_mode(0o600);
        let permissions_apply = std::fs::metadata(&relic).is_err();
        let outcome = hydrator.hydrate_shared().await;
        set_mode(0o700);

        assert_eq!(outcome.is_err(), permissions_apply);
        let _ = std::fs::remove_dir_all(&target);
    }

    #[tokio::test]
    async fn a_sidecar_without_an_image_lands_without_becoming_a_context() {
        let tag = "lone-sidecar";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let name = sidecar_name(CTX_B);
        let bytes = meta_json(CTX_B, "ctx_b", "d");
        std::fs::write(
            bucket.join(format!("gen-{:020}/files/{name}", 1)),
            bytes.as_bytes(),
        )
        .unwrap();
        edit_manifest(&bucket, 1, |manifest| {
            let entry = ManifestFile::of(bytes.as_bytes());
            manifest.files.insert(name.clone(), entry);
        });
        let target = scratch(&format!("{tag}-target"));

        let hydrator = prepared(&bucket, &target, tag).await.unwrap();

        assert_eq!(std::fs::read_to_string(target.join(&name)).unwrap(), bytes);
        assert_eq!(hydrator.context_stems(), [CTX_A]);
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_tail_on_an_unchanged_snapshot_is_kept_without_downloading_the_snapshot() {
        let tag = "tail-no-download";
        let bucket = scratch(&format!("{tag}-bucket"));
        let target = scratch(&format!("{tag}-target"));
        let base = Some(("base", 3));
        lay_flushed_generation(&bucket, 2, Lane::Graph, base);
        let tail = lay_former_writer(&bucket, &target, tag, Lane::Graph, base, 4);
        std::fs::remove_file(published_path(&bucket, 2, &Lane::Graph.snapshot())).unwrap();

        let hydrator = prepared(&bucket, &target, tag).await.expect("hydrates");
        hydrator.ensure_context(CTX_A).unwrap();

        assert_tail(&target, Lane::Graph, &tail, true, tag);
        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_log_with_records_of_this_server_is_not_cut_like_a_downloaded_one() {
        let mut writer = LiveWriter::shipping_schema_a("own-records").await;
        writer.record("白鷹");
        writer.ship().await;
        let target = scratch("own-records-target");
        let policy = LanePolicy::KeepAckedTail;
        let hydrator = reader_of(&writer, writer.manifest().await, &target, policy);
        let name = format!("{CTX_A}.wal.jsonl");
        let root = ship::gen_root(&StorePath::default(), 1);
        let shipped = writer.manifest().await.lanes[&name];
        let mut log = std::fs::read(writer.dir.join(&name)).unwrap();
        let first_line = log.iter().position(|&byte| byte == b'\n').unwrap() + 1;
        let shorter = ManifestLane {
            len: first_line as u64,
            crc: crate::crc32c::crc32c(&log[..first_line]),
            ..shipped
        };
        log.extend_from_slice(b"{\"seq\":9}\n");
        std::fs::write(target.join(&name), &log).unwrap();

        for lane in [shipped, shorter] {
            let fetched = hydrator.fetch_lane_if_stale(&root, &name, lane).await;
            assert!(!fetched.unwrap());
            assert_eq!(std::fs::read(target.join(&name)).unwrap(), log);
        }
        writer.clean_up(&target);
    }

    #[tokio::test]
    async fn a_log_segment_missing_for_a_moment_is_asked_for_again() {
        let tag = "segment-for-a-moment";
        let (bucket, writer) = shipped_bucket(tag, true).await;
        let name = format!("{CTX_A}.wal.jsonl");
        let segment = ship::gen_root(&StorePath::default(), 1)
            .join("wal")
            .join(name.as_str())
            .join(ship::segment_name(0, 0));
        assert!(bucket.join(segment.as_ref()).exists());
        let store = interrupted_at(&bucket, segment, || {
            Err(object_store::Error::NotFound {
                path: "segment".to_string(),
                source: "not listed yet".into(),
            })
        });
        let target = scratch(&format!("{tag}-target"));
        let (root, url) = (StorePath::default(), url_of(tag));
        let hydrator = prepare(&store, &root, &url, &target, false).await;

        hydrator.unwrap().unwrap().ensure_context(CTX_A).unwrap();

        assert_eq!(
            std::fs::read(target.join(&name)).unwrap(),
            std::fs::read(writer.join(&name)).unwrap()
        );
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
