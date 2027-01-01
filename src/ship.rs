//! Continuous replication of the data directory to object storage —
//! "WAL shipping" — and the restore path back out of a bucket
//! (issue #127). This is the second durability tier: a local crash
//! still loses nothing (the WAL's own claim, unchanged); losing the
//! machine or the volume now costs only the shipping lag, because a
//! bucket in another failure domain holds a continuously-refreshed
//! copy of every file family.
//!
//! # What ships
//!
//! Everything the data directory holds, split by how it changes:
//!
//! - **Published files** — every file that appears via
//!   stage-then-rename (`storage::write_atomic`): images, meta,
//!   sources, passage snapshots, the derived sidecars, `group` records,
//!   the OAuth grant store, and the crash markers. Immutable once
//!   visible, so each is uploaded whole when its signature (inode,
//!   length, mtime) changes.
//! - **The two log lanes** — the graph WAL (`{stem}.wal.jsonl`) and
//!   the passage log (`{stem}.passages.wal.jsonl`) mutate in place
//!   (append, and occasionally truncate/reset), so they are tailed
//!   instead: each cycle ships the newly-appended complete records as
//!   one immutable segment object.
//!
//! The shipper POLLS. Nothing on the write path signals it, blocks on
//! it, or even knows it exists — "shipping stays off the write path"
//! is structural, not a promise. The one integration point runs the
//! other way: the flusher consults [`ShipProgress`] before its
//! housekeeping WAL reset so the tail it is about to empty has been
//! shipped first (bounded — see [`ShipProgress::allows_reset`]), which
//! keeps the shipped stream gapless without ever delaying a write.
//!
//! # Log-lane correctness
//!
//! A tailed copy must never diverge from what replay would see. The
//! lane state remembers how many bytes it has shipped and the CRC-32C
//! of exactly those bytes; a cycle re-reads the file and:
//!
//! - prefix intact (same length-or-longer, same CRC over the shipped
//!   prefix): the new complete records append as the next segment of
//!   the current SERIES;
//! - prefix gone (file shrank: a post-flush reset, a rollback of an
//!   unacknowledged batch) or rewritten (a rollback followed by new
//!   appends over the same offsets, or a delete + re-create): the
//!   local log and the shipped series have diverged, so the lane's
//!   PARENT SNAPSHOT (`.ctx` for the graph lane, `.passages.bin` for
//!   the passage lane) is uploaded FIRST, then a fresh series starts
//!   with the file's current contents;
//! - nothing shipped in the current series yet: an empty prefix matches
//!   any log, so the parent snapshot is uploaded FIRST here as well,
//!   and the series starts with the file's current contents.
//!
//! A lane that starts a series waits for the next scan while its
//! `context` is only half known: the image landed after this scan, or
//! the image and a shipped parent snapshot are both gone from disk,
//! which means a deletion is under way. When only the passage snapshot
//! is gone, the `context` was deleted and re-created, and the old
//! snapshot is retired before the new log ships.
//!
//! Restore concatenates only the newest series of each lane, so the
//! parent-snapshot-first order guarantees the snapshot's watermark
//! always reaches the series' first record: replay applies a gapless
//! suffix or nothing. Both shapes of local log surgery
//! (`wal::reset`, `wal::truncate_to`) land in the "prefix gone"
//! arm — neither needs to know shipping exists.
//!
//! # Epoch fencing
//!
//! The bucket is a second shared medium; the flock guards only its own
//! local directory, so two live processes on different volumes can
//! both hold their own lock and ship to the same bucket — a botched
//! restore, a second instance with the same env, a wedged-but-alive
//! old writer beside its replacement. Unfenced, that interleaves two
//! histories into one lineage.
//!
//! At startup the shipper claims a monotonic GENERATION: it lists
//! `fence/` and creates `fence/{N+1}` with a conditional create
//! (`PutMode::Create`), retrying upward until one create wins — the
//! only conditional primitive every backend (S3, GCS, Azure, local
//! files) supports, which is also why the fence is an immutable object
//! per generation rather than one mutated object. Everything the
//! claimant ships lives under `gen-{N+1}/`, so a deposed writer's
//! in-flight uploads land in its own superseded namespace and can
//! never corrupt the successor's. Before any cycle that has something
//! to upload, the shipper asks whether `fence/{N+2}` exists; if it
//! does, a newer claimant owns the bucket and this shipper FAIL-STOPS —
//! permanently, loudly (metric + `taguru::audit` line) — while the
//! serve path keeps running on its local truth. It does the same when
//! `fence/{N+1}` is gone or carries another `claim_id`: the bucket was
//! emptied, recreated or rolled back, and `gen-{N+1}/` may be another
//! writer's now. It asks that again right before it replaces `complete`
//! and before it deletes, because the uploads in between can take long. No TTL, no renewal, no
//! clock: failure semantics stay fail-stop and human-legible. The
//! fence object's body carries `{generation, holder, claimed_at}`, and
//! the `claim_id` the claimant recorded locally before it bid, so a
//! claim it could not finish recording is still known as its own. A
//! lease layer (a TTL, heartbeats) could be added later without
//! redesigning the medium — today's fence is a permanent lease with
//! TTL 0.
//!
//! # Bucket layout
//!
//! ```text
//! {prefix}/fence/{N:020}                       one immutable claim per generation
//! {prefix}/gen-{N:020}/complete                the manifest; restore requires it
//! {prefix}/gen-{N:020}/heartbeat               refreshed every minute while the writer lives
//! {prefix}/gen-{N:020}/retired                 written by a graceful stop whose last cycle shipped
//! {prefix}/gen-{N:020}/files/{filename}/{upload:010}   published files, one object per upload
//! {prefix}/gen-{N:020}/wal/{filename}/{series:010}-{seg:010}.jsonl
//! ```
//!
//! A generation written before issue #1277 keeps each published file at
//! `files/{filename}` instead; its manifest entries carry no `upload`.
//!
//! No object the bucket's `complete` names is ever overwritten or
//! deleted: a changed file or a restarted lane lands under a new key,
//! and a replaced or vanished file, or a vanished lane, is deleted only
//! once no manifest that may be in the bucket names it. A writer lost at
//! any point of a cycle therefore leaves the last manifest restorable. A
//! restarted lane's older series stay until the lane itself vanishes.
//!
//! `complete` carries the [`Manifest`] — the exact extent (length +
//! CRC-32C) of every file and lane a restore yields, refreshed after
//! each batch of uploads — so its existence still means "this generation
//! restores whole", and its body lets a reader verify every
//! downloaded byte and reuse local files without downloading at all
//! (the boot-from-bucket path, `crate::hydrate`). A `context` that
//! cannot ship (a corrupt line in its log, an unreadable file) stays in
//! the manifest as it last shipped whole. In a new generation the
//! shipper waits a minute for it and then copies that state over from
//! the newest older generation that has it; one no generation has is
//! left out. The manifest's `held_back` names both, so that replicas,
//! `taguru restore` and the next writer can tell. `heartbeat` and
//! `retired` feed that path's takeover guard: liveness and clean
//! shutdown as objects, read by the NEXT claimant's boot — pure
//! ergonomics on top of the fence, never a substitute for it.
//!
//! A restore reads the newest generation carrying `complete`,
//! and the result is a data directory the ordinary boot path loads —
//! crash-consistent by the same argument as a local crash, since every
//! shipped object is either a whole published file or a gapless run
//! of acknowledged log records.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use futures_util::StreamExt;
use object_store::path::Path as StorePath;
use object_store::{ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload};
// parking_lot, not std::sync: a panic while a lock is held must not
// poison it and brick the shipper's progress tracking for the rest of
// the process (the same reasoning as the registry — see Cargo.toml).
use parking_lot::Mutex;

use crate::registry::{AppState, Incarnation, Registration};

#[path = "ship/config.rs"]
mod config;
#[path = "ship/error.rs"]
mod error;
#[path = "ship/handle.rs"]
mod handle;
#[path = "ship/lag.rs"]
mod lag;
#[path = "ship/naming.rs"]
mod naming;
#[path = "ship/progress.rs"]
mod progress;
#[path = "ship/restore.rs"]
mod restore;
#[path = "ship/shipper.rs"]
mod shipper;

pub(crate) use config::{ReplicateConfig, open_store};
pub(crate) use error::ShipError;
use error::store_error;
pub(crate) use handle::spawn;
use naming::{
    COMPLETE_MARKER, EntryKind, FENCE_PREFIX, FenceBody, HEARTBEAT_INTERVAL, SchemaPair, classify,
    is_rebuildable, lane_prefix,
};
pub(crate) use naming::{
    HEARTBEAT_MARKER, Manifest, ManifestFile, ManifestLane, PendingClaim, REPLICATION_RECORD,
    RETIRED_MARKER, ReplicationRecord, TAKEOVER_GRACE, UnshippedWrites, complete_key, family_stem,
    fence_key, forget_landed_hydration, gen_root, lane_metric_labels, lane_stem,
    parent_snapshot_of, read_replication_record, record_unshipped_write, segment_name,
    write_replication_record,
};
pub(crate) use progress::{FileSig, ShipProgress};
use progress::{LaneState, ShippedFile};
use restore::claimed_generations_below;
pub(crate) use restore::{
    fetch, fetch_lane, newest_complete_generation, newest_complete_generation_below, read_manifest,
    run, verify_file_bytes, write_restored_file,
};
pub(crate) use shipper::{
    FenceInfo, OwnClaim, Shipper, WonClaim, beat_until_aborted, claim_next_generation,
    fence_holder, landed_claim, newest_fence, newest_seq, newest_unseen_generation, own_claim,
    recorded_claim_is_lost, retire_generation, with_won_bid,
};
// Re-exported only for the sibling test module below (`use super::*` in
// ship/tests.rs) — not reachable from outside `#[cfg(test)]` builds.
#[cfg(test)]
use progress::DEFAULT_DEFER_CAP_BYTES;
#[cfg(test)]
use restore::restore_into;

#[path = "ship/tests.rs"]
#[cfg(test)]
mod tests;

/// Shared by `config::tests` and `ship::tests`: both scrub the Azure
/// credential env vars to force a deterministic, credential-free
/// builder failure, and env vars are process-global — `cargo test`
/// runs tests in parallel within one process, so both call sites must
/// serialize on the same lock and restore exactly what they found,
/// even if the test panics mid-body.
#[cfg(test)]
pub(crate) mod test_support {
    use super::{FsPath, Manifest, PathBuf, StorePath, complete_key, gen_root};
    use parking_lot::Mutex;

    fn shipped_manifest(bucket: &FsPath, generation: u64) -> Manifest {
        let complete = complete_key(&gen_root(&StorePath::default(), generation));
        serde_json::from_slice(&std::fs::read(bucket.join(complete.as_ref())).unwrap()).unwrap()
    }

    pub(crate) fn published_key(bucket: &FsPath, generation: u64, name: &str) -> StorePath {
        shipped_manifest(bucket, generation).files[name]
            .key(&gen_root(&StorePath::default(), generation), name)
    }

    pub(crate) fn published_path(bucket: &FsPath, generation: u64, name: &str) -> PathBuf {
        bucket.join(published_key(bucket, generation, name).as_ref())
    }

    pub(crate) fn rewrite_as_a_pre_1277_generation(bucket: &FsPath, generation: u64) {
        let root = gen_root(&StorePath::default(), generation);
        let mut manifest = shipped_manifest(bucket, generation);
        for (name, file) in &mut manifest.files {
            let shipped = bucket.join(file.key(&root, name).as_ref());
            let bytes = std::fs::read(&shipped).unwrap();
            std::fs::remove_dir_all(shipped.parent().unwrap()).unwrap();
            file.upload.take().expect("a current entry is numbered");
            std::fs::write(bucket.join(file.key(&root, name).as_ref()), bytes).unwrap();
        }
        std::fs::write(
            bucket.join(complete_key(&root).as_ref()),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }

    static AZURE_ENV_LOCK: Mutex<()> = Mutex::new(());

    const AZURE_ENV_KEYS: [&str; 3] = [
        "AZURE_STORAGE_ACCOUNT_NAME",
        "AZURE_STORAGE_ACCOUNT_KEY",
        "AZURE_STORAGE_CONNECTION_STRING",
    ];

    /// Holds the lock and the pre-scrub values for its lifetime;
    /// `Drop` puts every key back exactly as found (present or
    /// absent), so a later test never inherits this one's scrub.
    pub(crate) struct ScrubbedAzureEnv {
        _lock: parking_lot::MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl ScrubbedAzureEnv {
        pub(crate) fn new() -> Self {
            let lock = AZURE_ENV_LOCK.lock();
            let saved = AZURE_ENV_KEYS
                .iter()
                .map(|&key| (key, std::env::var(key).ok()))
                .collect();
            for key in AZURE_ENV_KEYS {
                // SAFETY: serialized by `AZURE_ENV_LOCK` — no other
                // thread reads or writes these keys while this guard
                // (held for the lock's lifetime, via `_lock`) exists.
                unsafe { std::env::remove_var(key) };
            }
            Self { _lock: lock, saved }
        }
    }

    impl Drop for ScrubbedAzureEnv {
        fn drop(&mut self) {
            for (key, value) in &self.saved {
                // SAFETY: same lock, still held (`_lock` drops after
                // this body via field declaration order).
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }
}
