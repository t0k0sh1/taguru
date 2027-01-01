//! The serve-side handle onto the background shipping task: [`spawn`]
//! boots it, [`ShipperHandle::shutdown`] stops it and waits for its
//! final cycle.

use super::lag::{LagMeter, LagReporter};
use super::*;

/// The serve-side handle: signals the shipper to stop and waits for
/// its final cycle, so the post-drain flush (`main`'s shutdown runs
/// `flush_dirty` first) reaches the bucket before the process exits.
pub(crate) struct ShipperHandle {
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl ShipperHandle {
    pub(crate) async fn shutdown(self) {
        let _ = self.stop.send(true);
        if let Err(error) = self.task.await {
            tracing::warn!(%error, "replication task did not shut down cleanly");
        }
    }
}

fn report_claim_lost(state: &AppState, generation: u64) {
    state.metrics().record_replication_fenced();
    tracing::error!(
        target: "taguru::audit",
        generation,
        "replication FENCED: the bucket no longer holds this server's claim (it was emptied, \
         recreated or rolled back, or the claim's object under fence/ was deleted) — shipping \
         stopped for good; this server keeps serving its local data. Save what the bucket lacks \
         with `taguru export` before you restart this server to ship again: the start can refuse \
         this directory, and with --take-over it can drop local data unasked",
    );
}

fn report_fenced(state: &AppState, generation: Option<u64>, newer_generation: u64) {
    state.metrics().record_replication_fenced();
    tracing::error!(
        target: "taguru::audit",
        generation,
        newer_generation,
        "replication FENCED: a newer writer claimed the bucket — shipping stopped for good; \
         this server keeps serving its local data. Restarting with --take-over contests the \
         claim (make sure only one writer should exist), unless this directory was ever \
         hydrated from the bucket: then it can drop local changes the bucket lacks",
    );
}

/// Boots the shipper as one background task: claim a generation (unless
/// the boot already `claimed` one), then poll until told to stop (one
/// final cycle after the signal drains the shutdown flush) — or until
/// fenced or without its claim, which stops it for good.
///
/// Claiming inside the task keeps a slow or unreachable bucket off
/// the serve path: the server binds and answers while the claim
/// retries; every failure is surfaced through the metric and the log
/// rather than a refused boot. The ONE thing a boot refuses on is a
/// URL that does not even parse (`open_store` in the caller) — a typo
/// should fail loudly at start, an outage should not.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn(
    store: Arc<dyn ObjectStore>,
    root: StorePath,
    replicate: ReplicateConfig,
    data_dir: PathBuf,
    progress: Arc<ShipProgress>,
    state: AppState,
    hydration: Option<Arc<crate::hydrate::Hydrator>>,
    take_over: bool,
    claimed: Option<WonClaim>,
) -> ShipperHandle {
    let ReplicateConfig { url, interval } = replicate;
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(async move {
        let lag = LagReporter::new(LagMeter::new(
            data_dir.clone(),
            state.clone(),
            hydration.clone(),
        ));
        let retry_interval = interval.max(Duration::from_secs(1));
        let reading_baseline = async || {
            while !lag.read_baseline(store.as_ref(), &root).await {
                tokio::time::sleep(retry_interval).await;
            }
            std::future::pending::<()>().await;
        };
        let claimed = match claimed {
            Some(claim) => Some(Shipper::of_claimed_generation(
                claim,
                Arc::clone(&store),
                root.clone(),
                data_dir,
                progress,
                state.clone(),
                hydration,
            )),
            None => {
                let claiming = async {
                    loop {
                        let claim = Shipper::claim(
                            Arc::clone(&store),
                            root.clone(),
                            url.clone(),
                            data_dir.clone(),
                            Arc::clone(&progress),
                            state.clone(),
                            hydration.clone(),
                            take_over,
                        );
                        match claim.await {
                            Ok(shipper) => break Some(shipper),
                            Err(ShipError::Fenced { newer_generation }) => {
                                report_fenced(&state, None, newer_generation);
                                break None;
                            }
                            Err(error) => {
                                state.metrics().record_replication_error();
                                tracing::warn!(%error, "replication fence claim failed; retrying");
                            }
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(retry_interval) => {}
                            _ = stopped.changed() => break None,
                        }
                    }
                };
                tokio::select! {
                    biased;
                    claimed = claiming => claimed,
                    () = reading_baseline() => unreachable!("it waits for the claim to end"),
                    () = lag.keep_refreshing() => unreachable!("the refresh never ends"),
                }
            }
        };
        let shipping = async {
            if let Some(mut shipper) = claimed {
                shipper.lag = lag.clone();
                ship_until_stopped(shipper, &state, interval, &mut stopped).await;
            }
            while !*stopped.borrow() {
                lag.refresh().await;
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    _ = stopped.changed() => return,
                }
            }
        };
        tokio::select! {
            biased;
            () = shipping => {}
            () = reading_baseline() => unreachable!("it waits for the shipping to end"),
        }
    });
    ShipperHandle { stop, task }
}

pub(super) async fn ship_until_stopped(
    mut shipper: Shipper,
    state: &AppState,
    interval: Duration,
    stopped: &mut tokio::sync::watch::Receiver<bool>,
) {
    loop {
        let stopping = *stopped.borrow();
        if stopping {
            shipper.pair_patience = Duration::ZERO;
        }
        let drained = match shipper.cycle().await {
            Ok(_) => shipper.manifest_names_all_the_last_cycle_found(),
            Err(ShipError::Fenced { newer_generation }) => {
                // Fail-stop, permanently: the successor owns the
                // bucket. The serve path is untouched — it keeps
                // answering from its local truth — but nothing
                // more leaves this process, and both the metric
                // and the audit line say so.
                report_fenced(state, Some(shipper.claim.generation), newer_generation);
                break;
            }
            Err(ShipError::ClaimLost { generation }) => {
                report_claim_lost(state, generation);
                break;
            }
            Err(ShipError::Io(error) | ShipError::Local(error)) => {
                // Transient by assumption: the cursors did not
                // advance past anything unshipped, so the next
                // cycle retries exactly where this one failed.
                tracing::warn!(%error, "replication cycle failed; will retry");
                false
            }
            Err(ShipError::Permanent(error)) => {
                // Not fail-stop like `Fenced` — credentials can be
                // rotated back, a bucket policy can be relaxed —
                // but a bare "will retry" warning is exactly what
                // this class of failure does NOT deserve: it will
                // keep failing every cycle until an operator acts,
                // so it gets the same audit-log treatment `Fenced`
                // gets, minus the permanent latch.
                state.metrics().record_replication_permanent_error();
                // The ordinary log gets the store's own error text
                // (may name a path, a bucket, a rejected config
                // value); the audit line — like `Fenced`'s above —
                // stays fixed and structured, never interpolating
                // that external text, so audit output (often
                // shipped to a different, more broadly-read sink)
                // never carries whatever a cloud SDK chose to put
                // in an error message.
                tracing::warn!(
                    %error,
                    "replication cycle failed with a likely-permanent store error; \
                     will keep retrying"
                );
                tracing::error!(
                    target: "taguru::audit",
                    kind = "permanent_store",
                    "replication cycle failed with a likely-permanent store error \
                     (credentials, an unsupported operation, or invalid config) — \
                     will keep retrying, but this will not self-heal without \
                     operator action; see the preceding warning for the store's own \
                     error text",
                );
                false
            }
        };
        if stopping {
            if drained {
                // The final cycle above drained the post-flush state;
                // saying "cleanly stopped" is now true, and it is what
                // lets the next writer against this bucket start
                // without a takeover handshake.
                shipper.retire_generation().await;
            } else {
                tracing::warn!(
                    generation = shipper.claim.generation,
                    takeover_grace_secs = TAKEOVER_GRACE.as_secs(),
                    "the replication generation was not marked retired: its last cycle failed \
                     or left something unshipped, or the generation has no manifest yet, so the \
                     bucket may lack writes this server acknowledged; restart this server on \
                     the same data directory to ship them. A writer started elsewhere against \
                     this bucket would serve without them, and it is refused without \
                     --take-over only while this generation's last heartbeat is younger than \
                     the takeover grace"
                );
            }
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = stopped.changed() => {}
        }
    }
}
