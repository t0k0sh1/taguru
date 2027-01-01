//! Read replicas tailing the shipped WAL (issue #129): `serve
//! --replica` is issue #128's hydration running CONTINUOUSLY — poll
//! the bucket's newest complete manifest, re-verify what moved, land
//! it locally, and drop the loaded copies so the next read serves the
//! new bytes through the ordinary load path (image plus watermark
//! replay). A replica never claims a generation, never heartbeats,
//! never ships; epoch fencing already guarantees it cannot disturb
//! the writer, and refusing every mutating verb (the replica gate in
//! `main::routes`) guarantees clients cannot disturb IT.
//!
//! # What a replica promises
//!
//! Consistency is per `context`, at that `context`'s applied watermark:
//! one `context`'s reads are some exact prefix of the writer's
//! acknowledged history (a shipped-cycle boundary), but two `contexts`
//! may sit at different cycles — cross-`context` skew is possible — and
//! staleness is bounded by the writer's shipping lag plus this
//! replica's poll interval. `/metrics` shows the per-`context`
//! arithmetic (`taguru_replica_*`): applied vs newest-shipped seq per
//! lane, and how long a lane has been behind. Reads never block on
//! the bucket: an unreachable bucket freezes the replica at its last
//! watermark (and the poll-age metric says so) instead of failing
//! reads.
//!
//! # What may write to the cache, and when
//!
//! Steady state, only the hydrator/tailer touch the data directory —
//! every locally-derived persistence path (usage counters, BM25
//! flushes, eviction's passage compaction) is suppressed under the
//! replica role. BOOT is the one deliberate exception: `boot_with`'s
//! scan may finish a shipped mid-rename and reconcile `group` records
//! exactly as any boot does. Those one-shot writes cannot loop — the
//! tailer's first diff detects any byte that diverged from the
//! manifest and refetches it, converging the cache — and keeping the
//! boot path identical to the writer's is what keeps a replica's view
//! of a directory from ever meaning something different than a
//! writer's would.
//!
//! # Promotion is manual, and a restart
//!
//! The series decision (#127) stands: no lease, no auto-failover. A
//! replica is promoted by stopping it and starting the same data
//! directory as the writer (`serve` without `--replica`): the
//! directory is already a verified cache at its watermark, so the
//! restart re-verifies cheaply (matching bytes are reused), and the
//! new writer's claim fences the old one wherever it is. The takeover
//! guard applies exactly as documented in `hydrate`: a cleanly
//! retired predecessor promotes without ceremony; a crashed one, or
//! one stopped before its generation was complete, demands
//! `--take-over` until it ages out. What promotion cannot
//! recover is stated plainly: the old writer's acknowledged-but-
//! unshipped tail — the async-replication RPO, read straight off the
//! replica's lag metrics before flipping.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use object_store::ObjectStore;
use object_store::path::Path as StorePath;
// parking_lot, not std::sync: a panic while the lock is held must not
// poison it and brick the write-refusal's fence-holder reporting for
// the rest of the process (the same reasoning as the registry — see
// Cargo.toml).
use parking_lot::Mutex;

use crate::hydrate::{self, Hydrator};
use crate::registry::AppState;
use crate::ship;

/// What the write-refusal needs to say: where writes actually go.
/// `writer_url` is the operator's own routing statement
/// (`TAGURU_WRITER_URL` — the name clients should call); the fence
/// holder is what the bucket says (`HOSTNAME#pid` at claim time),
/// kept fresh by the tailer as a best-effort supplement.
#[derive(Debug, Default)]
pub struct ReplicaInfo {
    writer_url: Option<String>,
    fence: Mutex<Option<(u64, Option<String>)>>,
}

impl ReplicaInfo {
    pub(crate) fn new(writer_url: Option<String>) -> Self {
        Self {
            writer_url,
            fence: Mutex::new(None),
        }
    }

    fn note_fence(&self, generation: u64, holder: Option<String>) {
        *self.fence.lock() = Some((generation, holder));
    }

    /// The refusal body every mutating verb answers with. Names the
    /// writer as precisely as this replica can: the operator-stated
    /// URL first, the bucket's fence holder as evidence, and an
    /// honest "no writer known" when the bucket has neither.
    pub fn refusal(&self) -> String {
        let mut message = String::from(
            "this instance is a read replica: it serves every retrieval \
                          verb, but writes go to the writer",
        );
        if let Some(url) = &self.writer_url {
            message.push_str(&format!(" at {url}"));
        }
        match &*self.fence.lock() {
            Some((generation, Some(holder))) => {
                message.push_str(&format!(
                    " (replication generation {generation}, claimed by {holder})"
                ));
            }
            Some((generation, None)) => {
                message.push_str(&format!(" (replication generation {generation})"));
            }
            None if self.writer_url.is_none() => {
                message.push_str(" (none known to the bucket yet)");
            }
            None => {}
        }
        message
    }
}

/// The serve-side handle: signals the tailer to stop and joins it.
pub(crate) struct TailerHandle {
    stop: Arc<AtomicBool>,
    wake: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

/// Bound on `TailerHandle::shutdown`'s wait for the tailer thread.
/// `poll_once` chains several sequential bucket calls (a fence lookup,
/// `newest_complete_generation`, `read_manifest`, `hydrate_shared`,
/// one `ensure_context` per stale stem) with no per-await cancellation
/// — `stop` is only checked between whole polls and once inside the
/// per-stem worklist loop, never at the earlier await points — so a
/// single hung bucket call can hold up the whole cycle. `object_store`
/// defaults each individual call's own timeout to 30s; this is a
/// multiple of that; margin for several such calls landing in one
/// cycle, not a promise that the tailer itself stops by then.
const TAILER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(90);

impl TailerHandle {
    /// Signals stop and waits for the tailer, bounded. `shutdown` runs
    /// inside `main`'s own shutdown sequence
    /// (`tokio::task::block_in_place(|| tailer.shutdown())`) — a plain
    /// `JoinHandle::join` here would block the WHOLE process's clean
    /// exit for as long as a hung poll takes, which `poll_once`'s lack
    /// of per-await cancellation (see [`TAILER_SHUTDOWN_TIMEOUT`])
    /// could make indefinite in the worst case.
    pub(crate) fn shutdown(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.wake.send(());
        match join_bounded(self.thread, TAILER_SHUTDOWN_TIMEOUT) {
            JoinOutcome::Clean => {}
            JoinOutcome::Panicked => tracing::warn!("replica tailer did not shut down cleanly"),
            JoinOutcome::TimedOut => tracing::warn!(
                timeout_secs = TAILER_SHUTDOWN_TIMEOUT.as_secs(),
                "replica tailer did not stop within the shutdown timeout (a bucket call is \
                 likely hung); continuing shutdown without it",
            ),
            JoinOutcome::CouldNotSpawnWatchdog => tracing::warn!(
                "could not spawn a thread to bound the replica tailer's shutdown wait; \
                 the tailer thread is now unjoined and will finish on its own"
            ),
        }
    }
}

#[derive(Debug)]
enum JoinOutcome {
    Clean,
    Panicked,
    TimedOut,
    CouldNotSpawnWatchdog,
}

/// Joins `thread`, bounded by `timeout` — `JoinHandle::join` itself
/// has no timeout in std, so the join runs on a detached helper
/// thread instead, and the caller waits on THAT thread through a
/// channel it can time out on. Only one thread may ever call
/// `JoinHandle::join` on a given handle, which is why this spawns a
/// helper rather than racing the join against a timer directly.
///
/// Past the bound, this returns `TimedOut` and the original `thread`
/// stays unjoined — not aborted, not signaled, just no longer waited
/// on. It finishes on its own (or is torn down with the process) at
/// whatever pace the thing it is blocked on allows.
fn join_bounded(thread: std::thread::JoinHandle<()>, timeout: Duration) -> JoinOutcome {
    let (done, waited) = std::sync::mpsc::channel();
    let joiner = std::thread::Builder::new()
        .name("taguru-replica-shutdown-wait".into())
        .spawn(move || {
            let clean = thread.join().is_ok();
            let _ = done.send(clean);
        });
    let Ok(joiner) = joiner else {
        // `thread` moved into the closure above regardless of whether
        // the spawn itself succeeded — std hands back no way to
        // reclaim it from a failed `spawn`, so there is no "join it
        // directly" fallback left to fall back to.
        return JoinOutcome::CouldNotSpawnWatchdog;
    };
    let outcome = match waited.recv_timeout(timeout) {
        Ok(true) => JoinOutcome::Clean,
        Ok(false) => JoinOutcome::Panicked,
        Err(_) => JoinOutcome::TimedOut,
    };
    // Detached either way: joining the watchdog here would just
    // reintroduce the unbounded wait this function exists to avoid
    // (the watchdog itself only returns once ITS join finishes).
    drop(joiner);
    outcome
}

/// Boots the tailer on its own thread (with its own small runtime,
/// like every hydration worker): poll, apply, sleep, forever. The
/// FIRST pass doubles as the background fill — a fresh boot's
/// families are all stale relative to the manifest, so the tailer
/// materializes whatever the pinned preload and first touch have not,
/// and the lag metrics settle to zero as it goes.
pub(crate) fn spawn(
    store: Arc<dyn ObjectStore>,
    root: StorePath,
    replicate: ship::ReplicateConfig,
    data_dir: PathBuf,
    state: AppState,
    hydrator: Arc<Hydrator>,
    info: Arc<ReplicaInfo>,
) -> TailerHandle {
    let ship::ReplicateConfig { url, interval } = replicate;
    let stop = Arc::new(AtomicBool::new(false));
    let (wake, waker) = std::sync::mpsc::channel::<()>();
    let stopping = Arc::clone(&stop);
    // A separate handle for the panic branch below: `state` itself
    // moves into the guarded closure, and a panic there (most
    // realistically the runtime build — resource exhaustion, not a
    // logic bug) must still be able to record and log it.
    let state_on_panic = state.clone();
    let thread = std::thread::Builder::new()
        .name("taguru-replica".into())
        .spawn(move || {
            // Guarded for the same reason `spawn_flusher`'s tick is
            // (`main.rs`): this thread's `JoinHandle` result is never
            // inspected on the success path, so an unguarded panic —
            // most plausibly the runtime build below, but any bug
            // anywhere in the loop counts too — would silently stop
            // tailing forever: no `record_replica_poll` call, no log,
            // nothing but `/metrics` quietly freezing at its last
            // watermark with no signal that it will never move again.
            let message = catch_and_describe_panic(std::panic::AssertUnwindSafe(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("building the replica tailer runtime");
                let mut tailer = Tailer {
                    store,
                    root,
                    url,
                    data_dir,
                    state,
                    hydrator,
                    info,
                    stop: stopping,
                    manifest_stamp: None,
                    fence_seen: None,
                    pending_refresh: Default::default(),
                    held_back: Default::default(),
                };
                loop {
                    match runtime.block_on(tailer.poll_once()) {
                        Ok(()) => tailer.state.metrics().record_replica_poll(true),
                        Err(error) => {
                            tailer.state.metrics().record_replica_poll(false);
                            tracing::warn!(%error, "replica poll failed; will retry");
                        }
                    }
                    if tailer.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    match waker.recv_timeout(interval) {
                        // A wake or a closed channel both mean "stop now".
                        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            }));
            if message.is_some() {
                // Not "poll failed; will retry" — there is no retry
                // left, the thread is unwinding — so this reuses the
                // poll-error counter (the closest existing alertable
                // series) at error level, distinguishable from an
                // ordinary poll failure's warn. The payload itself is
                // never logged: the guard spans the whole tailer body,
                // so an arbitrary panic!()/unwrap() anywhere under it
                // could carry user data, credentials, or another
                // high-cardinality value — only the fixed message goes
                // out.
                state_on_panic.metrics().record_replica_poll(false);
                tracing::error!(
                    "replica tailer thread panicked and will not resume tailing; \
                     /metrics will stop advancing until the process restarts"
                );
            }
        })
        .expect("spawning the replica tailer thread");
    TailerHandle { stop, wake, thread }
}

/// Runs `body`, catching a panic instead of letting it unwind past the
/// caller — `None` on ordinary completion, `Some(message)` on a panic,
/// with the payload's text recovered the same way `std::panic`'s
/// default hook does (a `String` or `&str` payload, which covers
/// `panic!`/`.expect`/`.unwrap`; anything else names itself generically
/// rather than silently losing the panic).
fn catch_and_describe_panic(body: impl FnOnce() + std::panic::UnwindSafe) -> Option<String> {
    std::panic::catch_unwind(body).err().map(|payload| {
        if let Some(s) = payload.downcast_ref::<String>() {
            s.clone()
        } else if let Some(s) = payload.downcast_ref::<&str>() {
            (*s).to_string()
        } else {
            "replica tailer panicked with a non-string payload".to_string()
        }
    })
}

struct Tailer {
    store: Arc<dyn ObjectStore>,
    root: StorePath,
    url: String,
    data_dir: PathBuf,
    state: AppState,
    hydrator: Arc<Hydrator>,
    info: Arc<ReplicaInfo>,
    stop: Arc<AtomicBool>,
    /// The followed manifest as last applied in full: its generation
    /// and the `complete` object's [`hydrate::ObjectStamp`] (store-clock
    /// `last_modified` plus ETag/version — the timestamp alone is
    /// 1s-granular on cloud stores and would hide same-second re-PUTs).
    /// Advanced only after a whole diff lands, so a partial failure
    /// re-reads and re-diffs — retarget is idempotent and settled
    /// families skip in O(1).
    manifest_stamp: Option<(u64, hydrate::ObjectStamp)>,
    /// The newest fence generation whose body was fetched (one GET
    /// per new claimant, for the refusal's holder string).
    fence_seen: Option<u64>,
    /// Stems owed a [`AppState::replica_refresh`]: added when
    /// `retarget` reports them stale, removed only once a poll
    /// actually refreshes them. The debt outlives the staleness
    /// signal — when this tailer's own hydration attempt fails and a
    /// per-request loader (`ensure_hot`, the passage first touch)
    /// completes the same stem before the next poll, `retarget` sees
    /// the family signature already current and never reports the
    /// stem stale again, yet the entry's in-memory meta (pinned,
    /// description, revision/cache bookkeeping) was never re-read.
    pending_refresh: std::collections::BTreeSet<String>,
    held_back: std::collections::BTreeMap<String, u64>,
}

impl Tailer {
    /// One poll: cheap when nothing moved (a fence list plus a couple
    /// of HEADs), a verified diff-and-apply when something did.
    async fn poll_once(&mut self) -> std::io::Result<()> {
        let fence = ship::newest_fence(&self.store, &self.root)
            .await
            .map_err(std::io::Error::from)?;
        if let Some(fence) = fence
            && self.fence_seen != Some(fence.generation)
        {
            let holder =
                ship::fence_holder(self.store.as_ref(), &self.root, fence.generation).await;
            let resolved = holder.is_some();
            self.info.note_fence(fence.generation, holder);
            // A transient GET failure must not silence the refusal's
            // holder line for this generation forever: only a resolved
            // body settles the lookup; an unresolved one retries next
            // poll (one small GET — a fence body that genuinely never
            // parses costs that per poll, and nothing else).
            if resolved {
                self.fence_seen = Some(fence.generation);
            }
        }
        let generation =
            match ship::newest_complete_generation(self.store.as_ref(), &self.root).await {
                Ok(generation) => generation,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // Nothing complete to tail (a virgin bucket, or a
                    // claimant mid-baseline): keep serving what we
                    // have; the next poll keeps looking.
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
        let generation_root = ship::gen_root(&self.root, generation);
        let stamp = hydrate::head_stamp(&self.store, &ship::complete_key(&generation_root))
            .await?
            .ok_or_else(|| {
                std::io::Error::other(format!(
                    "generation {generation}: complete marker vanished between listing and head"
                ))
            })?;
        self.state.metrics().note_replica_manifest(stamp.modified);
        if let Some((applied_generation, applied_stamp)) = &self.manifest_stamp
            && *applied_generation == generation
            && *applied_stamp == stamp
        {
            return Ok(());
        }

        let Some(manifest) = ship::read_manifest(self.store.as_ref(), &generation_root).await?
        else {
            tracing::warn!(
                generation,
                "the newest complete generation predates the shipping manifest; \
                 staying at the last verified watermark until a writer ships once"
            );
            return Ok(());
        };

        // Not `self.hydrator.generation() != Some(generation)`: retarget()
        // below commits the new generation to the hydrator before this
        // poll's own hydration can fail, so a retry after a failed switch
        // would see its own prior attempt's already-committed target and
        // wrongly compute `false` — silently skipping the lane reset and
        // replication-record write further down on the very poll meant to
        // finish that switch. `manifest_stamp`'s generation only advances
        // once a poll fully succeeds, so it stays a reliable "last fully
        // reconciled generation" across any number of failed retries.
        let previous_generation = self
            .manifest_stamp
            .as_ref()
            .map(|(generation, _)| *generation);
        let switched = previous_generation != Some(generation);
        if switched {
            tracing::info!(
                generation,
                from = previous_generation,
                "the bucket lineage moved to a new generation; re-verifying the cache \
                 against it"
            );
            ship::forget_landed_hydration(&self.data_dir)?;
        }

        let report = self
            .hydrator
            .retarget(generation, generation_root, manifest.clone());
        self.state.metrics().note_replica_generation(generation);
        // Stale stems join the refresh debt BEFORE anything below can
        // fail the poll; the worklist is the whole debt, not this
        // retarget's report — a stem whose hydration a per-request
        // loader completed after this tailer's own failed attempt (a
        // family fetch below, or `hydrate_shared` erroring out of the
        // whole poll) never turns stale again, but its refresh is
        // still owed (`ensure_context` on a settled stem is O(1), so
        // paying the debt late costs one meta re-read, not a
        // re-hydration).
        self.pending_refresh.extend(report.stale.iter().cloned());
        for stem in &report.stale {
            self.state.replica_note_replaced_vectors(stem);
        }
        for stem in &report.vanished {
            if let Some(name) = self.state.replica_deregister(stem) {
                tracing::info!(context = %name, "the lineage no longer carries this context; dropping it");
            }
            // By stem, and outside the deregister guard: the lag rows
            // are keyed on the stem and may exist even for a stem
            // that never registered (a failed lane still notes its
            // shipped side).
            self.state.metrics().forget_replica_context(stem);
            self.pending_refresh.remove(stem);
        }
        // Shared files (groups, the grant store, every sidecar meta)
        // next, so the per-family passes below see fresh metas and the
        // relics of vanished families leave the disk.
        self.hydrator.hydrate_shared().await?;
        self.state.replica_reload_groups();

        let worklist: Vec<String> = self.pending_refresh.iter().cloned().collect();
        let mut failed: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for stem in &worklist {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            let Some(name) = self.state.replica_register(stem) else {
                // A family the boot scan would refuse (a pre-id sidecar
                // or stem, or a foreign id — `replica_register` already
                // warned): never hydrated, never refreshed, and it must
                // count as failed or the per-lane metrics below (keyed
                // on `failed`) would report this lane as fully caught up.
                failed.insert(stem.as_str());
                continue;
            };
            if let Err(error) = self.hydrator.ensure_context(stem) {
                tracing::warn!(
                    context = %name,
                    %error,
                    "tailing this context failed; it stays at its last watermark"
                );
                failed.insert(stem.as_str());
                continue;
            }
            self.state.replica_refresh(stem);
            self.pending_refresh.remove(stem);
        }
        // Applied seqs are per-lineage, so a switch must clear the old
        // lineage's rows before this poll's own repopulation below —
        // but ONLY here, immediately adjacent to that repopulation,
        // with nothing fallible in between: every earlier `?`/early
        // return in this function (the fence/generation/manifest
        // lookups, `hydrate_shared`, the worklist loop's `stop` check
        // above) now runs BEFORE this point, so any of them exiting
        // early leaves the previous lineage's rows exactly as they
        // were instead of clearing them and then never refilling —
        // stale-but-present beats a blank `/metrics` for however long
        // (up to indefinitely, if it coincides with shutdown) the next
        // successful poll takes to arrive.
        if switched {
            self.state.metrics().reset_replica_lanes();
        }
        for stem in self.held_back.keys() {
            if !failed.contains(stem.as_str()) {
                self.state.metrics().forget_replica_context(stem);
            }
        }
        // Lag rows for every lane the manifest carries. A family that
        // landed (this pass or any earlier one — retarget reported
        // only the moved ones) is applied AT the shipped seq; one that
        // failed keeps its old applied value (or none) and shows the
        // gap, with the age counting from the first poll that saw it
        // behind.
        for (lane_name, lane) in &manifest.lanes {
            let (context, lane_label) = ship::lane_metric_labels(&self.state, lane_name);
            let stem = ship::lane_stem(lane_name);
            if failed.contains(stem) {
                self.state
                    .metrics()
                    .note_replica_shipped(stem, &context, lane_label, lane.seq);
            } else {
                self.state
                    .metrics()
                    .note_replica_lane(stem, &context, lane_label, lane.seq, lane.seq);
            }
        }
        for (stem, since) in &manifest.held_back {
            let context = self.state.name_of_stem(stem);
            self.state
                .metrics()
                .note_replica_held_back(stem, &context, *since);
        }
        let is_known = |stem: &String| self.held_back.contains_key(stem);
        if !manifest.held_back.keys().all(is_known) {
            manifest.warn_of_held_back_contexts();
        }
        if failed.is_empty() {
            self.held_back.clone_from(&manifest.held_back);
        } else {
            self.held_back.extend(manifest.held_back.clone());
        }
        if !failed.is_empty() {
            return Err(std::io::Error::other(format!(
                "{} context families could not be tailed; retrying next poll",
                failed.len()
            )));
        }
        if switched {
            // The record's `hydrated_from` is a VERIFIED watermark —
            // degraded boots trust it — so it advances only after the
            // whole diff landed. A crash mid-switch leaves the record
            // naming the last fully-applied generation: an honest
            // claim for an unreachable-bucket boot, and a reachable
            // one re-verifies against the newest lineage regardless.
            ship::write_replication_record(
                &self.data_dir,
                &ship::ReplicationRecord {
                    url: self.url.clone(),
                    claimed_generation: None,
                    claim_id: None,
                    claims_since: None,
                    hydrated_from: Some(generation),
                    hydrated_manifest: None,
                    hydration_landed: false,
                    pending_claim: None,
                },
            )?;
        }
        self.manifest_stamp = Some((generation, stamp));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ship::test_support::published_path;
    use crate::ship::{ShipProgress, Shipper};
    use crate::wal::{self, WalOp};
    use std::path::Path as FsPath;

    /// The hand-laid fixture families' ids: canonical context ids, the
    /// only stem shape a boot or the tailer registers (ADR 0045). Their
    /// sidecars keep the display names `ctx_a`/`ctx_b` the directory
    /// lookups and metric labels read.
    const CTX_A: &str = "00000000-0000-4000-8000-00000000000a";
    const CTX_B: &str = "00000000-0000-4000-8000-00000000000b";

    /// A fixture family's sidecar as a writer of this build lays it.
    fn meta_json(stem: &str, name: &str, description: &str) -> String {
        format!(r#"{{"id":"{stem}","name":"{name}","description":"{description}","pinned":false}}"#)
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("taguru-replica-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn local_store(bucket: &FsPath) -> Arc<dyn ObjectStore> {
        Arc::new(object_store::local::LocalFileSystem::new_with_prefix(bucket).unwrap())
    }

    /// Delegates everything to `inner`, delaying every read
    /// (`get_opts` — which `head()`'s default implementation also
    /// routes through) by `delay`. Standing in for a slow bucket call:
    /// every `poll_once` reads at least the `complete` marker via
    /// `newest_complete_generation`'s `head()`, so wrapping the store a
    /// tailer is spawned against makes ONE poll cycle take at least
    /// `delay`, deterministically.
    #[derive(Debug)]
    struct SlowStore {
        inner: Arc<dyn ObjectStore>,
        delay: Duration,
    }

    impl std::fmt::Display for SlowStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "SlowStore({})", self.inner)
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for SlowStore {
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
            tokio::time::sleep(self.delay).await;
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

    /// Delegates everything to `inner` except `get_opts` on one
    /// specific key, which always answers a non-`NotFound` error —
    /// `newest_complete_generation`'s `head()` check on a candidate
    /// generation's `complete` marker must fail the whole poll loudly
    /// on this, not treat it as "not this one, try older" the way a
    /// genuine `NotFound` is meant to (#618). `head()`'s default
    /// implementation routes through `get_opts`, so overriding that
    /// alone is enough to reach it.
    #[derive(Debug)]
    struct FailsGetOnStore {
        inner: Arc<dyn ObjectStore>,
        fails_on: StorePath,
    }

    impl std::fmt::Display for FailsGetOnStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "FailsGetOnStore({})", self.inner)
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for FailsGetOnStore {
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
                return Err(object_store::Error::Generic {
                    store: "fails-get",
                    source: "injected non-NotFound get failure".into(),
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

    /// A store whose `list()` panics unconditionally — `newest_fence`
    /// (`ship::newest_fence`) calls it as the very FIRST thing
    /// `poll_once` does, so spawning a tailer against this store
    /// panics deterministically on its first poll, no timing or
    /// network fault injection needed.
    #[derive(Debug)]
    struct PanickingStore;

    impl std::fmt::Display for PanickingStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "PanickingStore")
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for PanickingStore {
        async fn put_opts(
            &self,
            _location: &StorePath,
            _payload: object_store::PutPayload,
            _opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            unimplemented!()
        }

        async fn put_multipart_opts(
            &self,
            _location: &StorePath,
            _opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            unimplemented!()
        }

        async fn get_opts(
            &self,
            _location: &StorePath,
            _options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            unimplemented!()
        }

        fn delete_stream(
            &self,
            _locations: futures_util::stream::BoxStream<'static, object_store::Result<StorePath>>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<StorePath>> {
            unimplemented!()
        }

        fn list(
            &self,
            _prefix: Option<&StorePath>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            panic!("injected panic for testing the replica tailer's panic guard");
        }

        async fn list_with_delimiter(
            &self,
            _prefix: Option<&StorePath>,
        ) -> object_store::Result<object_store::ListResult> {
            unimplemented!()
        }

        async fn copy_opts(
            &self,
            _from: &StorePath,
            _to: &StorePath,
            _options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            unimplemented!()
        }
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

    fn url_of(tag: &str) -> String {
        format!("file://taguru-replica-test-{tag}")
    }

    /// A bucket holding one `context` whose graph lane spans TWO shipped
    /// segments — the shape the torn-segment fault needs.
    async fn two_segment_bucket(tag: &str) -> (PathBuf, PathBuf) {
        let bucket = scratch(&format!("{tag}-bucket"));
        let writer = scratch(&format!("{tag}-writer"));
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
        wal::append_batch(
            &writer.join(format!("{CTX_A}.wal.jsonl")),
            2,
            &[associate("b")],
        )
        .unwrap();
        shipper.cycle().await.unwrap();
        shipper.retire_generation().await;
        (bucket, writer)
    }

    fn tailer_for(
        bucket: &FsPath,
        url: String,
        data_dir: PathBuf,
        state: AppState,
        hydrator: Arc<Hydrator>,
    ) -> Tailer {
        Tailer {
            store: local_store(bucket),
            root: StorePath::default(),
            url,
            data_dir,
            state,
            hydrator,
            info: Arc::new(ReplicaInfo::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            manifest_stamp: None,
            fence_seen: None,
            pending_refresh: Default::default(),
            held_back: Default::default(),
        }
    }

    fn scrape(state: &AppState) -> String {
        state.metrics().render_prometheus(&state.gauge_snapshot())
    }

    /// #618: `newest_complete_generation`'s `head()` check on the
    /// newest candidate generation must fail the WHOLE poll loudly on
    /// a non-`NotFound` error — only a genuine `NotFound` means "not
    /// this one, keep looking older"; anything else (a permissions
    /// error, a transient store fault surfaced as something other than
    /// 404) must not be swallowed the same way.
    #[tokio::test]
    async fn a_non_notfound_head_failure_on_the_complete_marker_fails_the_poll() {
        let (bucket, _writer) = two_segment_bucket("head-fails").await;
        let url = url_of("head-fails");
        let store = local_store(&bucket);
        let target = scratch("head-fails-target");
        let hydrator =
            crate::hydrate::prepare_replica(&store, &StorePath::default(), &url, &target)
                .await
                .expect("hydrates");
        let state = AppState::boot(target.clone(), 64 * 1024 * 1024, None).unwrap();
        state.metrics().set_replica_mode();

        let failing: Arc<dyn ObjectStore> = Arc::new(FailsGetOnStore {
            inner: local_store(&bucket),
            fails_on: ship::complete_key(&ship::gen_root(&StorePath::default(), 1)),
        });
        let mut tailer = Tailer {
            store: failing,
            root: StorePath::default(),
            url,
            data_dir: target.clone(),
            state,
            hydrator,
            info: Arc::new(ReplicaInfo::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            manifest_stamp: None,
            fence_seen: None,
            pending_refresh: Default::default(),
            held_back: Default::default(),
        };
        let error = tailer.poll_once().await.expect_err(
            "a non-NotFound head failure must fail the poll, not be silently treated as \
             'nothing complete yet'",
        );
        assert_ne!(error.kind(), std::io::ErrorKind::NotFound, "{error}");

        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// #618: the very FIRST poll against a bucket whose fence already
    /// names a claimant must resolve the holder line — a `fence_seen`
    /// gate backwards (comparing for equality instead of inequality)
    /// would skip this on the first sighting of a generation and only
    /// ever fire on a REPEAT of one already seen, meaning it would
    /// never fire at all under normal monotonic generations.
    #[tokio::test]
    async fn a_first_poll_against_an_existing_fence_resolves_the_holder_line() {
        let (bucket, _writer) = two_segment_bucket("fence-first-poll").await;
        let url = url_of("fence-first-poll");
        let store = local_store(&bucket);
        let target = scratch("fence-first-poll-target");
        let hydrator =
            crate::hydrate::prepare_replica(&store, &StorePath::default(), &url, &target)
                .await
                .expect("hydrates");
        let state = AppState::boot(target.clone(), 64 * 1024 * 1024, None).unwrap();
        state.metrics().set_replica_mode();
        let mut tailer = tailer_for(&bucket, url, target.clone(), state, hydrator);
        assert!(
            tailer.info.refusal().contains("none known"),
            "before any poll, nothing is known yet: {}",
            tailer.info.refusal()
        );

        // The fixture's own expected holder string, fetched
        // independently — asserting only the ABSENCE of "none known"
        // would also pass if `note_fence` resolved a `None` holder
        // (still no "none known" phrase, but not what this test is
        // pinning): the poll must actually carry the real holder text.
        let expected_holder = ship::fence_holder(store.as_ref(), &StorePath::default(), 1)
            .await
            .expect("the fixture's own writer claimed generation 1");

        tailer.poll_once().await.expect("the poll completes");
        let refusal = tailer.info.refusal();
        assert!(
            refusal.contains("claimed by") && refusal.contains(&expected_holder),
            "the very first poll against an existing fence must resolve the holder \
             line, not wait for a repeat poll of the same generation: {refusal}"
        );

        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// #618: the OTHER half of the guard above — a genuine `NotFound`
    /// (a claimant exists but nothing has completed a baseline yet)
    /// must stay a quiet `Ok(())`, not propagate as an error; a mutant
    /// disabling the guard entirely would fail every such poll loudly.
    #[tokio::test]
    async fn a_poll_before_any_generation_completes_is_a_quiet_ok() {
        let bucket = scratch("no-complete-yet-bucket");
        let writer = scratch("no-complete-yet-writer");
        let writer_state = AppState::boot(writer.clone(), 64 * 1024 * 1024, None).unwrap();
        // A claim writes the fence eagerly, before any cycle — no
        // `cycle()` call here, so nothing ever completes a baseline.
        let _shipper = Shipper::claim(
            local_store(&bucket),
            StorePath::default(),
            url_of("no-complete-yet"),
            writer.clone(),
            Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
            writer_state,
            None,
            true,
        )
        .await
        .unwrap();

        let url = url_of("no-complete-yet");
        let store = local_store(&bucket);
        let target = scratch("no-complete-yet-target");
        let hydrator =
            crate::hydrate::prepare_replica(&store, &StorePath::default(), &url, &target)
                .await
                .expect("a fence with no complete generation is still a valid replica boot");
        let state = AppState::boot(target.clone(), 64 * 1024 * 1024, None).unwrap();
        state.metrics().set_replica_mode();
        let mut tailer = tailer_for(&bucket, url, target.clone(), state, hydrator);
        tailer
            .poll_once()
            .await
            .expect("a fence with no complete generation yet must be a quiet Ok, not an error");

        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_context_the_writer_cannot_ship_is_reported_behind() {
        let (bucket, writer) = two_segment_bucket("held-back").await;
        let url = url_of("held-back");
        let store = local_store(&bucket);
        let target = scratch("held-back-target");
        let root = StorePath::default();
        let hydrator = crate::hydrate::prepare_replica(&store, &root, &url, &target)
            .await
            .expect("hydrates");
        let state = AppState::boot(target.clone(), 64 * 1024 * 1024, None).unwrap();
        state.metrics().set_replica_mode();
        let mut tailer = tailer_for(&bucket, url, target.clone(), state.clone(), hydrator);
        let row = |id: &str| {
            let text = scrape(&state);
            let prefix = "taguru_replica_behind_seconds{";
            let id = format!("context_id=\"{id}\",lane=\"graph\"}} ");
            text.lines()
                .find(|line| line.starts_with(prefix) && line.contains(&id))
                .map(|line| line.rsplit(' ').next().unwrap().parse::<u64>().unwrap())
        };
        let publish = |held_back: &[(&str, u64)]| {
            let complete = bucket.join(ship::complete_key(&ship::gen_root(&root, 1)).as_ref());
            let mut manifest: ship::Manifest =
                serde_json::from_slice(&std::fs::read(&complete).unwrap()).unwrap();
            manifest.held_back = held_back
                .iter()
                .map(|(stem, since)| (stem.to_string(), *since))
                .collect();
            std::fs::write(&complete, serde_json::to_vec(&manifest).unwrap()).unwrap();
        };

        tailer.poll_once().await.unwrap();
        assert_eq!(row(CTX_A), Some(0));
        publish(&[(CTX_A, 1_000), (CTX_B, 1_000)]);
        tailer.poll_once().await.unwrap();
        assert!(row(CTX_A).unwrap() > 1_000_000);
        assert!(row(CTX_B).unwrap() > 1_000_000);
        publish(&[(CTX_A, u64::MAX)]);
        tailer.poll_once().await.unwrap();
        assert_eq!(row(CTX_A), Some(1), "a writer's clock ahead of ours");
        assert_eq!(row(CTX_B), None);
        publish(&[]);
        tailer.poll_once().await.unwrap();
        assert_eq!(row(CTX_A), Some(0));

        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_torn_segment_fails_the_poll_cleanly_and_heals_on_recovery() {
        let (bucket, writer) = two_segment_bucket("torn").await;
        let url = url_of("torn");
        let store = local_store(&bucket);
        let target = scratch("torn-target");
        let hydrator =
            crate::hydrate::prepare_replica(&store, &StorePath::default(), &url, &target)
                .await
                .expect("hydrates");
        let state = AppState::boot(target.clone(), 64 * 1024 * 1024, None).unwrap();
        state.metrics().set_replica_mode();

        // Tear the lane: the manifest advertises two segments; the
        // second vanishes mid-poll (an eventual-consistency read, a
        // mid-upload crash — the shape is the same).
        let lane_dir = bucket
            .join("gen-00000000000000000001")
            .join("wal")
            .join(format!("{CTX_A}.wal.jsonl"));
        let segments: Vec<_> = std::fs::read_dir(&lane_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(segments.len(), 2, "the fixture ships two segments");
        let torn = lane_dir.join("torn-aside");
        std::fs::rename(segments.iter().max().unwrap(), &torn).unwrap();

        let mut tailer = tailer_for(
            &bucket,
            url.clone(),
            target.clone(),
            state.clone(),
            hydrator,
        );
        let error = tailer
            .poll_once()
            .await
            .expect_err("a torn lane fails the poll");
        assert!(error.to_string().contains("could not be tailed"), "{error}");
        assert!(
            !target.join(format!("{CTX_A}.wal.jsonl")).exists(),
            "an un-assemblable lane lands nothing — no partial file"
        );
        let text = scrape(&state);
        assert!(
            text.contains(&format!("taguru_replica_shipped_seq{{context=\"ctx_a\",context_id=\"{CTX_A}\",lane=\"graph\"}} 2")),
            "{text}"
        );
        assert!(
            text.contains(&format!("taguru_replica_applied_seq{{context=\"ctx_a\",context_id=\"{CTX_A}\",lane=\"graph\"}} 0")),
            "{text}"
        );

        // The segment returns; the next poll heals the family whole.
        std::fs::rename(&torn, segments.iter().max().unwrap()).unwrap();
        tailer
            .poll_once()
            .await
            .expect("the retry lands the family");
        assert_eq!(
            std::fs::read(target.join(format!("{CTX_A}.wal.jsonl"))).unwrap(),
            std::fs::read(writer.join(format!("{CTX_A}.wal.jsonl"))).unwrap(),
            "the healed lane is byte-identical to the shipped stream"
        );
        let text = scrape(&state);
        assert!(
            text.contains(&format!("taguru_replica_applied_seq{{context=\"ctx_a\",context_id=\"{CTX_A}\",lane=\"graph\"}} 2")),
            "{text}"
        );
        assert!(
            text.contains(&format!("taguru_replica_behind_seconds{{context=\"ctx_a\",context_id=\"{CTX_A}\",lane=\"graph\"}} 0")),
            "{text}"
        );

        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// The refresh debt outlives the staleness signal: when the
    /// tailer's own hydration attempt fails and a per-request loader
    /// completes the same stem before the next poll, `retarget` sees
    /// the family signature already current and never reports the stem
    /// stale again — without the remembered debt, the entry's
    /// in-memory meta (description, pinned) would stay frozen at the
    /// pre-failure state indefinitely while the served data is fresh.
    #[tokio::test]
    async fn a_refresh_owed_from_a_failed_poll_lands_even_when_a_reader_hydrates_first() {
        let bucket = scratch("owed-bucket");
        let writer = scratch("owed-writer");
        std::fs::write(writer.join(format!("{CTX_A}.ctx")), b"image-v1").unwrap();
        std::fs::write(
            writer.join(format!("{CTX_A}.meta.json")),
            meta_json(CTX_A, "ctx_a", "old"),
        )
        .unwrap();
        wal::append_batch(
            &writer.join(format!("{CTX_A}.wal.jsonl")),
            1,
            &[associate("a")],
        )
        .unwrap();
        let writer_state = AppState::boot(writer.clone(), 64 * 1024 * 1024, None).unwrap();
        let mut shipper = Shipper::claim(
            local_store(&bucket),
            StorePath::default(),
            url_of("owed"),
            writer.clone(),
            Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
            writer_state,
            None,
            true,
        )
        .await
        .unwrap();
        shipper.cycle().await.unwrap();

        let url = url_of("owed");
        let store = local_store(&bucket);
        let target = scratch("owed-target");
        let hydrator =
            crate::hydrate::prepare_replica(&store, &StorePath::default(), &url, &target)
                .await
                .expect("hydrates");
        let state = AppState::boot(target.clone(), 64 * 1024 * 1024, None).unwrap();
        state.metrics().set_replica_mode();
        let mut tailer = tailer_for(
            &bucket,
            url.clone(),
            target.clone(),
            state.clone(),
            hydrator.clone(),
        );
        tailer.poll_once().await.expect("the first manifest lands");
        assert_eq!(state.directory_entry("ctx_a").unwrap().description, "old");

        // The writer moves the meta and ships a second segment.
        std::fs::write(
            writer.join(format!("{CTX_A}.meta.json")),
            meta_json(CTX_A, "ctx_a", "new"),
        )
        .unwrap();
        wal::append_batch(
            &writer.join(format!("{CTX_A}.wal.jsonl")),
            2,
            &[associate("b")],
        )
        .unwrap();
        shipper.cycle().await.unwrap();
        shipper.retire_generation().await;

        // Tear the new segment: the tailer's own attempt fails, the
        // refresh is skipped, and the manifest stamp does not advance.
        let lane_dir = bucket
            .join("gen-00000000000000000001")
            .join("wal")
            .join(format!("{CTX_A}.wal.jsonl"));
        let segments: Vec<_> = std::fs::read_dir(&lane_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        let torn = lane_dir.join("torn-aside");
        std::fs::rename(segments.iter().max().unwrap(), &torn).unwrap();
        tailer
            .poll_once()
            .await
            .expect_err("the torn lane fails this poll");

        // The transient clears and a per-request loader (ensure_hot's
        // shape) hydrates the stem first: the family signature is now
        // current, so the next retarget will not report it stale.
        std::fs::rename(&torn, segments.iter().max().unwrap()).unwrap();
        hydrator
            .ensure_context(CTX_A)
            .expect("the reader's own hydration lands");
        assert_eq!(
            state.directory_entry("ctx_a").unwrap().description,
            "old",
            "hydration alone re-reads no meta — the refresh is still owed"
        );

        tailer.poll_once().await.expect("the owed refresh lands");
        assert_eq!(
            state.directory_entry("ctx_a").unwrap().description,
            "new",
            "the remembered debt must pay out even though retarget \
             reported nothing stale"
        );

        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// The debt must be recorded before `hydrate_shared` can fail the
    /// poll: a torn shared object (here the published meta.json)
    /// aborts the poll before any family applies — and if a
    /// per-request loader hydrates the stem before the next poll,
    /// retarget never reports it stale again, so a debt recorded only
    /// after the shared pass would have been lost with the error.
    #[tokio::test]
    async fn a_refresh_owed_survives_a_shared_hydration_failure() {
        let bucket = scratch("shared-owed-bucket");
        let writer = scratch("shared-owed-writer");
        std::fs::write(writer.join(format!("{CTX_A}.ctx")), b"image-v1").unwrap();
        std::fs::write(
            writer.join(format!("{CTX_A}.meta.json")),
            meta_json(CTX_A, "ctx_a", "old"),
        )
        .unwrap();
        wal::append_batch(
            &writer.join(format!("{CTX_A}.wal.jsonl")),
            1,
            &[associate("a")],
        )
        .unwrap();
        let writer_state = AppState::boot(writer.clone(), 64 * 1024 * 1024, None).unwrap();
        let mut shipper = Shipper::claim(
            local_store(&bucket),
            StorePath::default(),
            url_of("shared-owed"),
            writer.clone(),
            Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
            writer_state,
            None,
            true,
        )
        .await
        .unwrap();
        shipper.cycle().await.unwrap();

        let url = url_of("shared-owed");
        let store = local_store(&bucket);
        let target = scratch("shared-owed-target");
        let hydrator =
            crate::hydrate::prepare_replica(&store, &StorePath::default(), &url, &target)
                .await
                .expect("hydrates");
        let state = AppState::boot(target.clone(), 64 * 1024 * 1024, None).unwrap();
        state.metrics().set_replica_mode();
        let mut tailer = tailer_for(
            &bucket,
            url.clone(),
            target.clone(),
            state.clone(),
            hydrator.clone(),
        );
        tailer.poll_once().await.expect("the first manifest lands");
        assert_eq!(state.directory_entry("ctx_a").unwrap().description, "old");

        std::fs::write(
            writer.join(format!("{CTX_A}.meta.json")),
            meta_json(CTX_A, "ctx_a", "new"),
        )
        .unwrap();
        wal::append_batch(
            &writer.join(format!("{CTX_A}.wal.jsonl")),
            2,
            &[associate("b")],
        )
        .unwrap();
        shipper.cycle().await.unwrap();
        shipper.retire_generation().await;

        // Tear the published meta object: the shared pass fails the
        // whole poll before any family is even attempted.
        let meta_object = published_path(&bucket, 1, &format!("{CTX_A}.meta.json"));
        let torn = meta_object.with_extension("torn-aside");
        std::fs::rename(&meta_object, &torn).unwrap();
        tailer
            .poll_once()
            .await
            .expect_err("a torn shared object fails the poll");

        // The transient clears and a reader hydrates the family first:
        // the next retarget will not report the stem stale.
        std::fs::rename(&torn, &meta_object).unwrap();
        hydrator
            .ensure_context(CTX_A)
            .expect("the reader's own hydration lands");
        assert_eq!(
            state.directory_entry("ctx_a").unwrap().description,
            "old",
            "hydration alone re-reads no meta — the refresh is still owed"
        );

        tailer.poll_once().await.expect("the owed refresh lands");
        assert_eq!(
            state.directory_entry("ctx_a").unwrap().description,
            "new",
            "a debt recorded only after the shared pass would have been \
             lost with the error"
        );

        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// #617 item 1: a generation switch whose shared-hydration pass
    /// fails must leave the PREVIOUS lineage's replica_lag rows in
    /// place, not blank them — `reset_replica_lanes` used to run right
    /// after `retarget()`, well before `hydrate_shared`'s `?` could
    /// abort the poll, so a failure there left `/metrics` reporting no
    /// lag rows at all for every `context` until some later poll
    /// succeeded all the way through.
    #[tokio::test]
    async fn a_failed_switch_leaves_the_previous_lineages_lag_rows_intact() {
        let bucket = scratch("switch-blackout-bucket");
        let writer = scratch("switch-blackout-writer");
        std::fs::write(writer.join(format!("{CTX_A}.ctx")), b"image-v1").unwrap();
        std::fs::write(
            writer.join(format!("{CTX_A}.meta.json")),
            meta_json(CTX_A, "ctx_a", "old"),
        )
        .unwrap();
        wal::append_batch(
            &writer.join(format!("{CTX_A}.wal.jsonl")),
            1,
            &[associate("a")],
        )
        .unwrap();
        let writer_state = AppState::boot(writer.clone(), 64 * 1024 * 1024, None).unwrap();
        let mut shipper = Shipper::claim(
            local_store(&bucket),
            StorePath::default(),
            url_of("switch-blackout"),
            writer.clone(),
            Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
            writer_state,
            None,
            true,
        )
        .await
        .unwrap();
        shipper.cycle().await.unwrap();

        let url = url_of("switch-blackout");
        let store = local_store(&bucket);
        let target = scratch("switch-blackout-target");
        let hydrator =
            crate::hydrate::prepare_replica(&store, &StorePath::default(), &url, &target)
                .await
                .expect("hydrates");
        let state = AppState::boot(target.clone(), 64 * 1024 * 1024, None).unwrap();
        state.metrics().set_replica_mode();
        let mut tailer = tailer_for(
            &bucket,
            url.clone(),
            target.clone(),
            state.clone(),
            hydrator,
        );
        tailer.poll_once().await.expect("the first manifest lands");
        let before = scrape(&state);
        assert!(
            before.contains(&format!("taguru_replica_applied_seq{{context=\"ctx_a\",context_id=\"{CTX_A}\",lane=\"graph\"}} 1")),
            "{before}"
        );

        // A second, genuinely NEW generation (a fresh claim, same
        // writer directory reused just to produce another shipped
        // baseline) — `switched` will be true on the tailer's next
        // poll. The first shipper (and the flock its `AppState`
        // holds) must drop before re-booting `writer`.
        shipper.retire_generation().await;
        drop(shipper);
        // Change the meta content before the second baseline: a
        // byte-identical local copy from generation 1 would make
        // `hydrate_shared` reuse it without ever attempting a
        // download, which would make tearing the remote object below
        // invisible.
        std::fs::write(
            writer.join(format!("{CTX_A}.meta.json")),
            meta_json(CTX_A, "ctx_a", "new"),
        )
        .unwrap();
        let writer_state = AppState::boot(writer.clone(), 64 * 1024 * 1024, None).unwrap();
        let mut second_shipper = Shipper::claim(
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
        second_shipper.cycle().await.unwrap();

        // Tear the new generation's published meta object: the shared
        // pass fails the whole poll before any per-family repopulation
        // runs.
        let meta_object = published_path(&bucket, 2, &format!("{CTX_A}.meta.json"));
        std::fs::rename(&meta_object, meta_object.with_extension("torn-aside")).unwrap();

        tailer
            .poll_once()
            .await
            .expect_err("a torn shared object on the new generation fails the poll");

        let after = scrape(&state);
        assert!(
            after.contains(&format!("taguru_replica_applied_seq{{context=\"ctx_a\",context_id=\"{CTX_A}\",lane=\"graph\"}} 1")),
            "the previous lineage's lag row must survive a failed switch, not go blank: {after}"
        );

        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// #634 review: `switched` must stay true across a failed-then-
    /// retried generation switch, not just for the poll where the
    /// failure happens — `Hydrator::retarget` commits the new
    /// generation before `hydrate_shared` can fail, so a `switched`
    /// computed from the hydrator's OWN generation sees no switch on
    /// the retry (it already reads the new generation from the earlier
    /// failed attempt) and skips `reset_replica_lanes`, leaving a lane
    /// the new generation's manifest no longer carries stuck at its
    /// stale value forever instead of being dropped on the poll that
    /// actually finishes the switch.
    #[tokio::test]
    async fn a_lane_absent_from_the_new_generation_is_dropped_on_a_switch_that_only_succeeds_on_retry()
     {
        let bucket = scratch("switch-retry-bucket");
        let writer = scratch("switch-retry-writer");
        std::fs::write(writer.join(format!("{CTX_A}.ctx")), b"image-v1").unwrap();
        std::fs::write(
            writer.join(format!("{CTX_A}.meta.json")),
            meta_json(CTX_A, "ctx_a", "a"),
        )
        .unwrap();
        wal::append_batch(
            &writer.join(format!("{CTX_A}.wal.jsonl")),
            1,
            &[associate("a")],
        )
        .unwrap();
        std::fs::write(writer.join(format!("{CTX_B}.ctx")), b"image-v1").unwrap();
        std::fs::write(
            writer.join(format!("{CTX_B}.meta.json")),
            meta_json(CTX_B, "ctx_b", "b"),
        )
        .unwrap();
        wal::append_batch(
            &writer.join(format!("{CTX_B}.wal.jsonl")),
            1,
            &[associate("b")],
        )
        .unwrap();
        let writer_state = AppState::boot(writer.clone(), 64 * 1024 * 1024, None).unwrap();
        let mut shipper = Shipper::claim(
            local_store(&bucket),
            StorePath::default(),
            url_of("switch-retry"),
            writer.clone(),
            Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
            writer_state,
            None,
            true,
        )
        .await
        .unwrap();
        shipper.cycle().await.unwrap();
        shipper.retire_generation().await;
        drop(shipper);

        let url = url_of("switch-retry");
        let store = local_store(&bucket);
        let target = scratch("switch-retry-target");
        let hydrator =
            crate::hydrate::prepare_replica(&store, &StorePath::default(), &url, &target)
                .await
                .expect("hydrates");
        let state = AppState::boot(target.clone(), 64 * 1024 * 1024, None).unwrap();
        state.metrics().set_replica_mode();
        let mut tailer = tailer_for(
            &bucket,
            url.clone(),
            target.clone(),
            state.clone(),
            hydrator,
        );
        tailer.poll_once().await.expect("the first manifest lands");
        let before = scrape(&state);
        assert!(
            before.contains(&format!("taguru_replica_applied_seq{{context=\"ctx_b\",context_id=\"{CTX_B}\",lane=\"graph\"}} 1")),
            "{before}"
        );

        // Generation 2 drops only ctx_b's graph LANE — ctx_b's `.ctx`
        // and `.meta.json` survive untouched, so the context itself
        // does not vanish (retarget's stale/vanished bookkeeping is
        // stem-level, driven by the published family files, and never
        // sees this at all — only `reset_replica_lanes` can clear the
        // row a lane like this leaves behind). ctx_a's meta changes so
        // `hydrate_shared` cannot skip the download via a byte-identical
        // local copy (which would make tearing the remote object below
        // invisible).
        std::fs::remove_file(writer.join(format!("{CTX_B}.wal.jsonl"))).unwrap();
        std::fs::write(
            writer.join(format!("{CTX_A}.meta.json")),
            meta_json(CTX_A, "ctx_a", "a2"),
        )
        .unwrap();
        let writer_state = AppState::boot(writer.clone(), 64 * 1024 * 1024, None).unwrap();
        let mut second_shipper = Shipper::claim(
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
        second_shipper.cycle().await.unwrap();

        // Tear generation 2's published meta object so the shared pass
        // fails on the FIRST attempt to switch — `retarget()` has
        // already committed the hydrator to generation 2 by the time
        // this error surfaces.
        let meta_object = published_path(&bucket, 2, &format!("{CTX_A}.meta.json"));
        std::fs::rename(&meta_object, meta_object.with_extension("torn-aside")).unwrap();
        tailer
            .poll_once()
            .await
            .expect_err("a torn shared object on the new generation fails the poll");

        // Heal the object and retry: this poll must still recognize the
        // switch and clear ctx_b's now-vanished lane row, even though
        // the hydrator's own generation already reads 2 from the failed
        // attempt above.
        std::fs::rename(meta_object.with_extension("torn-aside"), &meta_object).unwrap();
        tailer
            .poll_once()
            .await
            .expect("the retried switch to generation 2 lands");

        let after = scrape(&state);
        assert!(
            !after.contains(&format!(
                "taguru_replica_applied_seq{{context=\"ctx_b\",context_id=\"{CTX_B}\""
            )),
            "a lane the new generation no longer carries must be dropped on the poll \
             that actually completes the switch, not left stale forever: {after}"
        );
        assert!(
            after.contains(&format!("taguru_replica_applied_seq{{context=\"ctx_a\",context_id=\"{CTX_A}\",lane=\"graph\"}}")),
            "{after}"
        );

        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_restart_mid_apply_re_verifies_the_cache_and_heals() {
        let (bucket, writer) = two_segment_bucket("midapply").await;
        let url = url_of("midapply");
        let store = local_store(&bucket);
        let target = scratch("midapply-target");
        let hydrator =
            crate::hydrate::prepare_replica(&store, &StorePath::default(), &url, &target)
                .await
                .expect("hydrates");
        let state = AppState::boot(target.clone(), 64 * 1024 * 1024, None).unwrap();
        let mut tailer = tailer_for(&bucket, url.clone(), target.clone(), state, hydrator);
        tailer.poll_once().await.expect("the first sync lands");
        drop(tailer);

        // A crash mid-apply, restaged: one family member torn to
        // garbage, another missing entirely.
        std::fs::write(target.join(format!("{CTX_A}.wal.jsonl")), b"torn mid-write").unwrap();
        std::fs::remove_file(target.join(format!("{CTX_A}.ctx"))).unwrap();

        // The restart's boot decision re-verifies the whole cache —
        // the same prepare a real `serve --replica` runs.
        let hydrator =
            crate::hydrate::prepare_replica(&store, &StorePath::default(), &url, &target)
                .await
                .expect("a cache re-verifies after a crash");
        hydrator.ensure_context(CTX_A).unwrap();
        assert_eq!(
            std::fs::read(target.join(format!("{CTX_A}.ctx"))).unwrap(),
            b"image-v1"
        );
        assert_eq!(
            std::fs::read(target.join(format!("{CTX_A}.wal.jsonl"))).unwrap(),
            std::fs::read(writer.join(format!("{CTX_A}.wal.jsonl"))).unwrap(),
            "the torn lane is refetched whole"
        );

        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_poll_that_fails_midway_leaves_no_proof_that_the_directory_is_a_writers_own() {
        use std::os::unix::fs::PermissionsExt;
        let tag = "unproven";
        let (bucket, writer) = two_segment_bucket(tag).await;
        let url = url_of(tag);
        let store = local_store(&bucket);
        let target = scratch("unproven-target");
        let root = StorePath::default();
        let written = crate::hydrate::prepare(&store, &root, &url, &target, false)
            .await
            .unwrap()
            .expect("hydrates");
        written.ensure_context(CTX_A).unwrap();
        let sidecar = format!("{CTX_A}.meta.json");
        std::fs::write(target.join(&sidecar), b"patched").unwrap();

        let aside = bucket.with_extension("aside");
        std::fs::rename(&bucket, &aside).unwrap();
        std::fs::write(&bucket, b"unreachable").unwrap();
        let set_mode = |mode| {
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o555);
        let hydrator = crate::hydrate::prepare_replica(&store, &root, &url, &target)
            .await
            .expect("a cache boots degraded, even on a volume it cannot write");
        set_mode(0o755);
        std::fs::remove_file(&bucket).unwrap();
        std::fs::rename(&aside, &bucket).unwrap();
        let object = published_path(&bucket, 1, &sidecar);
        let hidden = object.with_extension("hidden");
        std::fs::rename(&object, &hidden).unwrap();
        let state = AppState::boot(scratch("unproven-state"), usize::MAX, None).unwrap();
        let mut tailer = tailer_for(&bucket, url.clone(), target.clone(), state, hydrator);
        tailer.poll_once().await.unwrap_err();
        std::fs::rename(&hidden, &object).unwrap();

        crate::hydrate::prepare(&store, &root, &url, &target, false)
            .await
            .unwrap()
            .expect("a half-converted directory is verified against the bucket");
        for dir in [bucket, writer, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn last_poll_epoch(text: &str) -> u64 {
        text.lines()
            .find(|line| line.starts_with("taguru_replica_last_poll_success_timestamp_seconds "))
            .and_then(|line| line.split_whitespace().last())
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0)
    }

    /// #616 item 4: `TailerHandle::shutdown` must actually stop the
    /// tailer, not merely return — a real background tailer against a
    /// fast poll interval, stopped, then watched well past several
    /// more intervals: the poll-success epoch must not move again.
    /// (A `shutdown` body deleted outright would drop the handle
    /// without ever setting `stop`, so the thread — and the epoch —
    /// would keep moving underneath this exact assertion.)
    #[tokio::test]
    async fn shutdown_actually_stops_the_tailer_from_polling_further() {
        let (bucket, _writer) = two_segment_bucket("shutdown-stop").await;
        let url = url_of("shutdown-stop");
        let store = local_store(&bucket);
        let target = scratch("shutdown-stop-target");
        let hydrator =
            crate::hydrate::prepare_replica(&store, &StorePath::default(), &url, &target)
                .await
                .expect("hydrates");
        let state = AppState::boot(target.clone(), 64 * 1024 * 1024, None).unwrap();
        state.metrics().set_replica_mode();

        let handle = spawn(
            local_store(&bucket),
            StorePath::default(),
            ship::ReplicateConfig {
                url,
                interval: Duration::from_millis(20),
            },
            target.clone(),
            state.clone(),
            hydrator,
            Arc::new(ReplicaInfo::new(None)),
        );

        // At least one poll must land before stopping — otherwise a
        // slow test runner could shut the tailer down before it ever
        // polled once, and the assertion below would pass vacuously.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while last_poll_epoch(&scrape(&state)) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "no poll landed within 5s"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // `shutdown` blocks the calling thread (by design — see its
        // doc comment), so it needs to run off the async executor.
        tokio::task::spawn_blocking(move || handle.shutdown())
            .await
            .unwrap();
        let epoch_at_shutdown = last_poll_epoch(&scrape(&state));

        // Real code: the thread is gone by the time `shutdown()`
        // returns, so nothing can poll again — waiting well past
        // several more 20ms intervals must not move the epoch.
        // Mutated `shutdown` (a no-op): the thread keeps polling
        // every 20ms regardless and crosses into a new second well
        // within this wait, moving the epoch forward.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let epoch_after_wait = last_poll_epoch(&scrape(&state));
        assert_eq!(
            epoch_at_shutdown, epoch_after_wait,
            "no poll may land after shutdown() has returned"
        );

        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// #616 item 4, the precise property: `shutdown()` must BLOCK
    /// until the in-flight poll actually finishes, not merely return
    /// while it winds down on its own. A `shutdown` body deleted
    /// outright (dropping the handle with no explicit wait) happens to
    /// still stop the loop soon after — dropping the `wake` sender
    /// disconnects the channel the tailer's own sleep is waiting on —
    /// which is why the weaker "no poll lands after shutdown returns"
    /// property above does not catch that mutation: the timing is
    /// what distinguishes "waited for it" from "walked away and it
    /// happened to stop anyway".
    #[tokio::test]
    async fn shutdown_blocks_for_the_in_flight_poll_not_just_until_it_returns() {
        let (bucket, _writer) = two_segment_bucket("shutdown-blocks").await;
        let url = url_of("shutdown-blocks");
        let store = local_store(&bucket);
        let target = scratch("shutdown-blocks-target");
        let hydrator =
            crate::hydrate::prepare_replica(&store, &StorePath::default(), &url, &target)
                .await
                .expect("hydrates");
        let state = AppState::boot(target.clone(), 64 * 1024 * 1024, None).unwrap();
        state.metrics().set_replica_mode();

        let delay = Duration::from_millis(500);
        let slow: Arc<dyn ObjectStore> = Arc::new(SlowStore {
            inner: local_store(&bucket),
            delay,
        });
        let handle = spawn(
            slow,
            StorePath::default(),
            ship::ReplicateConfig {
                url,
                // Long enough that this test's own `shutdown()` call
                // always lands during the FIRST poll, never a later
                // one waiting out the interval.
                interval: Duration::from_secs(30),
            },
            target.clone(),
            state.clone(),
            hydrator,
            Arc::new(ReplicaInfo::new(None)),
        );

        // No wait here: `shutdown()` must correctly wait out a poll
        // that has not even reached its first slow read yet, same as
        // one already mid-read — both are "in flight" from the
        // caller's point of view the moment `spawn` returns.
        let started = std::time::Instant::now();
        tokio::task::spawn_blocking(move || handle.shutdown())
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed >= delay / 2,
            "shutdown() must block for the in-flight slow poll, not return immediately: {elapsed:?}"
        );
        // Delay-relative, not a fixed wall-clock ceiling: one poll can
        // touch several `get_opts` calls in sequence (the complete
        // marker's `head`, the manifest `get`, the shared-files pass,
        // one `ensure_context` read), each paying `delay` under
        // `SlowStore`, plus whatever scheduling slack a loaded CI
        // runner adds — a generous multiple of `delay` bounds that
        // without hard-coding a number unrelated to the fixture.
        let ceiling = delay * 20;
        assert!(
            elapsed < ceiling,
            "shutdown() must not block far longer than the slow polls it is waiting on: \
             {elapsed:?} (ceiling {ceiling:?})"
        );

        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// #617 item 4, the pure classification logic: a `String` payload
    /// (`panic!("...")`) and a `&'static str` payload (`.expect("...")`
    /// on a value with no `Debug`, or a bare string-literal panic
    /// message under some panic strategies) must both come back as
    /// readable text, and a body that completes normally must report
    /// no panic at all.
    #[test]
    fn catch_and_describe_panic_classifies_string_and_str_payloads() {
        assert_eq!(catch_and_describe_panic(|| {}), None);

        let owned = catch_and_describe_panic(|| panic!("owned {}", "boom")).unwrap();
        assert!(owned.contains("owned boom"), "{owned}");

        let literal = catch_and_describe_panic(|| panic!("literal boom")).unwrap();
        assert!(literal.contains("literal boom"), "{literal}");
    }

    /// #617 item 4, the wiring: a genuine panic inside the spawned
    /// tailer thread must be caught (the process does not abort),
    /// recorded (`taguru_replica_poll_errors_total` moves, the only
    /// signal `/metrics` has for "tailing stopped"), and must not
    /// leave `shutdown()` hanging afterward — the thread is already
    /// gone, so `join_bounded` must see that promptly rather than
    /// waiting out the full shutdown timeout for a thread that will
    /// never check `stop`. `PanickingStore::list` panics on the very
    /// first call `poll_once` makes (`newest_fence`), so this needs no
    /// timing or network fault injection to be deterministic.
    #[tokio::test]
    async fn a_panicking_poll_is_caught_recorded_and_does_not_hang_shutdown() {
        let bucket = scratch("panic-guard-bucket");
        std::fs::create_dir_all(&bucket).unwrap();
        let url = url_of("panic-guard");
        let real_store = local_store(&bucket);
        let target = scratch("panic-guard-target");
        let hydrator =
            crate::hydrate::prepare_replica(&real_store, &StorePath::default(), &url, &target)
                .await
                .expect("hydrates against an empty (virgin) bucket");
        let state = AppState::boot(target.clone(), 64 * 1024 * 1024, None).unwrap();
        state.metrics().set_replica_mode();

        let panicking: Arc<dyn ObjectStore> = Arc::new(PanickingStore);
        let handle = spawn(
            panicking,
            StorePath::default(),
            ship::ReplicateConfig {
                url,
                interval: Duration::from_millis(20),
            },
            target.clone(),
            state.clone(),
            hydrator,
            Arc::new(ReplicaInfo::new(None)),
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !scrape(&state).contains("taguru_replica_poll_errors_total 1") {
            assert!(
                std::time::Instant::now() < deadline,
                "the panic must be recorded within 5s: {}",
                scrape(&state)
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let started = std::time::Instant::now();
        tokio::task::spawn_blocking(move || handle.shutdown())
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "shutdown() must not hang waiting for an already-dead thread: {:?}",
            started.elapsed()
        );

        for dir in [bucket, target] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn the_refusal_names_what_the_replica_knows() {
        let bare = ReplicaInfo::new(None);
        assert!(bare.refusal().contains("none known"), "{}", bare.refusal());

        bare.note_fence(3, Some("db-1#42".into()));
        let named = bare.refusal();
        assert!(named.contains("generation 3"), "{named}");
        assert!(named.contains("db-1#42"), "{named}");

        let routed = ReplicaInfo::new(Some("http://writer.internal:8248".into()));
        assert!(
            routed.refusal().contains("http://writer.internal:8248"),
            "{}",
            routed.refusal()
        );
        // #618: a known writer URL but no fence claim seen YET must
        // not also claim "none known to the bucket" — that phrase is
        // for the bucket genuinely naming no writer, not for this
        // replica simply not having polled a fence claim yet.
        assert!(
            !routed.refusal().contains("none known"),
            "{}",
            routed.refusal()
        );
    }

    /// #616 item 4: `join_bounded` must return promptly on a thread
    /// that never finishes — standing in for `poll_once` stuck on a
    /// hung bucket call with no per-await cancellation — rather than
    /// blocking the caller (in production, the whole process's
    /// shutdown sequence) for as long as the thread takes.
    #[test]
    fn join_bounded_times_out_on_a_thread_that_never_finishes() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let _ = held.recv();
        });
        let started = std::time::Instant::now();
        let outcome = join_bounded(thread, Duration::from_millis(50));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "must return promptly instead of waiting for the hung thread: {:?}",
            started.elapsed()
        );
        assert!(matches!(outcome, JoinOutcome::TimedOut));
        // Release the leaked thread so it does not outlive the test
        // binary for no reason.
        let _ = release.send(());
    }

    /// The companion case: a thread that finishes well within the
    /// bound reports `Clean`, not a spurious timeout.
    #[test]
    fn join_bounded_reports_clean_for_a_thread_that_finishes_in_time() {
        let thread = std::thread::spawn(|| {});
        let outcome = join_bounded(thread, Duration::from_secs(5));
        assert!(matches!(outcome, JoinOutcome::Clean), "{outcome:?}");
    }

    /// And a thread whose body panics reports `Panicked`, matching
    /// what `shutdown` warns on today (`join().is_err()`).
    #[test]
    fn join_bounded_reports_panicked_for_a_thread_that_panics() {
        let thread = std::thread::Builder::new()
            .spawn(|| panic!("intentional panic for join_bounded's Panicked arm"))
            .unwrap();
        let outcome = join_bounded(thread, Duration::from_secs(5));
        assert!(matches!(outcome, JoinOutcome::Panicked), "{outcome:?}");
    }
}
