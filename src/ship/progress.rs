//! Shipping progress and cursor state: the flusher's window into how
//! far each log lane has shipped ([`ShipProgress`]), a published
//! file's change signature ([`FileSig`]) and last-shipped extent
//! ([`ShippedFile`]), and one log lane's shipping cursor
//! ([`LaneState`]).

use super::*;

/// The flusher's one window into shipping progress, consulted before
/// the GRAPH lane's housekeeping WAL reset (the one that follows a
/// successful image flush). Holding the reset until the tail has
/// shipped keeps the shipped stream gapless — the cheap, common path —
/// WITHOUT coupling correctness to it: a reset that proceeds anyway
/// (shipping stalled past the deferral budget, a rollback truncate,
/// or the passage log's post-compaction reset, none of which consult
/// this) just diverges the prefix, and the shipper answers with a
/// parent-snapshot-first series restart. The passage lane is excluded
/// on purpose: its reset rides a ratio- or quota-triggered compaction inside
/// the write path, and deferring it would re-fire whole-snapshot
/// rewrites on every store while the bucket lags — see the
/// `StateInner::ship_progress` doc in `registry.rs` for the full
/// argument.
///
/// Everything here is advisory and non-blocking: one mutexed map
/// touched by the shipper once per dirty cycle and read by the
/// flusher once per reset decision. No write ever waits on it.
pub(crate) struct ShipProgress {
    /// Log path → highest seq shipped from it.
    lanes: Mutex<BTreeMap<PathBuf, ShippedUpTo>>,
    /// Past this many bytes of un-shipped log, resets proceed anyway:
    /// a dead bucket must degrade REPLICATION (to snapshot-grade RPO,
    /// via the series-restart path), never the local server — an
    /// indefinitely-deferred reset would otherwise walk `wal_bytes`
    /// into the WAL cap and start refusing writes, putting shipping
    /// back on the write path through the side door.
    defer_cap_bytes: u64,
}

struct ShippedUpTo {
    incarnation: Incarnation,
    seq: u64,
}

/// Deferral budget before a housekeeping reset stops waiting for the
/// shipper. 64 MiB of retained-but-inert log is noise disk-wise, far
/// under the 256 MiB default WAL cap, and represents minutes of
/// backlog at any plausible write rate — a bucket outage longer than
/// that has already conceded the fine-grained RPO the deferral exists
/// to protect.
pub(super) const DEFAULT_DEFER_CAP_BYTES: u64 = 64 * 1024 * 1024;

impl ShipProgress {
    /// `wal_max_bytes` is `TAGURU_WAL_MAX_BYTES` (0 = unlimited): the
    /// per-`context` ceiling `logged_write`'s backstop refuses writes
    /// past (`engine.rs`'s `wal_max_bytes` check). Below the default
    /// deferral budget, deferring by the full [`DEFAULT_DEFER_CAP_BYTES`]
    /// would let this reset's own wait grow a log past THAT ceiling
    /// first — the deferral would then be the thing refusing writes,
    /// under a message that blames a failing flush. Capping the
    /// deferral at half the WAL ceiling leaves room for the writes a
    /// server keeps taking while the reset waits; at or above the
    /// default (every real deployment — `wal_max_bytes` defaults to
    /// 256 MiB, `0` is unlimited) the cap is exactly
    /// [`DEFAULT_DEFER_CAP_BYTES`], unchanged.
    pub(crate) fn new(wal_max_bytes: usize) -> Self {
        let defer_cap_bytes = match u64::try_from(wal_max_bytes) {
            Ok(0) => DEFAULT_DEFER_CAP_BYTES,
            Ok(cap) => DEFAULT_DEFER_CAP_BYTES.min(cap / 2),
            Err(_) => DEFAULT_DEFER_CAP_BYTES,
        };
        Self {
            lanes: Mutex::new(BTreeMap::new()),
            defer_cap_bytes,
        }
    }

    /// Records that everything up to `seq` in `log` is uploaded to the
    /// bucket. Called by the shipper only, before it is known whether
    /// a manifest that names those records lands, and not for a log
    /// whose `context` the cycle keeps as published. Until such a
    /// manifest lands, a restore can lack the newest of them. A log
    /// emptied in that time loses none, because the saved image holds
    /// them, but the bucket then catches up through the whole snapshot
    /// (#1521).
    pub(crate) fn note_shipped(&self, log: &FsPath, incarnation: Incarnation, seq: u64) {
        let shipped = ShippedUpTo { incarnation, seq };
        self.lanes.lock().insert(log.to_path_buf(), shipped);
    }

    /// Forgets a lane whose local file vanished (`context` deleted); a
    /// re-created `context` must not inherit the old lane's high-water
    /// mark or its first flush would defer forever waiting for seqs
    /// the new lane will never reach — the new lane restarts at 1.
    pub(super) fn forget(&self, log: &FsPath) {
        self.lanes.lock().remove(log);
    }

    /// Whether the housekeeping reset of `log` — about to discard every
    /// record at or below `watermark` — may proceed without opening a
    /// gap in the shipped stream. `log_bytes` is the file's current
    /// size, for the deferral budget.
    pub(crate) fn allows_reset(
        &self,
        log: &FsPath,
        incarnation: Incarnation,
        watermark: u64,
        log_bytes: u64,
    ) -> bool {
        if log_bytes >= self.defer_cap_bytes {
            return true;
        }
        // A lane the shipper has not reached yet ships from scratch on
        // its first visit — nothing shipped means nothing to keep
        // contiguous, EXCEPT that deferring here (returning false)
        // would be wrong forever for a server whose shipper died at
        // claim time. The shipper's own series-restart path covers the
        // gap either way, so unknown lanes defer only via the map:
        // absent entry = shipped nothing = defer until the first
        // segment lands or the budget runs out.
        let lanes = self.lanes.lock();
        let shipped = lanes.get(log).filter(|it| it.incarnation == incarnation);
        shipped.map_or(0, |it| it.seq) >= watermark
    }
}

/// One published file's change signature. Publication is always a
/// rename (`storage::commit_staged`), so a new version is a new inode —
/// length and mtime ride along for filesystems (and platforms) where
/// inode reuse could otherwise alias two versions within one mtime
/// granule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileSig {
    len: u64,
    mtime: Option<SystemTime>,
    ino: u64,
}

impl FileSig {
    pub(crate) fn of(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let ino = std::os::unix::fs::MetadataExt::ino(metadata);
        #[cfg(not(unix))]
        let ino = 0;
        Self {
            len: metadata.len(),
            mtime: metadata.modified().ok(),
            ino,
        }
    }

    pub(super) fn is_same_file(self, other: Self) -> bool {
        self.ino == other.ino
    }
}

/// One published file as last shipped: the change signature the scan
/// compares, plus the uploaded bytes' extent for the manifest.
#[derive(Debug, Clone, Copy)]
pub(super) struct ShippedFile {
    pub(super) sig: FileSig,
    pub(super) content: ManifestFile,
}

/// One log lane's shipping cursor — everything needed to prove the
/// next tail read is a strict continuation of what already shipped
/// (see the module doc's "Log-lane correctness").
#[derive(Clone)]
pub(super) struct LaneState {
    pub(super) series: u64,
    pub(super) next_seg: u64,
    /// Bytes of the local file already shipped (always a complete-line
    /// boundary), and the CRC-32C of exactly those bytes.
    pub(super) shipped_offset: u64,
    pub(super) shipped_crc: u32,
    /// Highest record seq shipped — [`ShipProgress`] and the lag
    /// metric speak seqs, not offsets.
    pub(super) shipped_seq: u64,
    /// The file's signature as of the last full read. Unchanged since
    /// then means that read already found everything the file
    /// currently has, so [`super::shipper::Shipper::ship_lane`] can
    /// skip re-reading the file and re-hashing the whole shipped
    /// prefix.
    pub(super) last_seen_sig: Option<FileSig>,
    pub(super) incarnation: Incarnation,
}

impl LaneState {
    pub(super) fn fresh(series: u64) -> Self {
        Self {
            series,
            next_seg: 0,
            shipped_offset: 0,
            shipped_crc: 0,
            shipped_seq: 0,
            last_seen_sig: None,
            incarnation: Incarnation::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #562 item 6: at or above the default WAL ceiling (every real
    /// deployment), the deferral budget is unaffected.
    #[test]
    fn defer_cap_stays_at_the_default_for_a_generous_wal_ceiling() {
        assert_eq!(
            ShipProgress::new(256 * 1024 * 1024).defer_cap_bytes,
            DEFAULT_DEFER_CAP_BYTES
        );
        // Unlimited (0) is at least as generous as the default.
        assert_eq!(
            ShipProgress::new(0).defer_cap_bytes,
            DEFAULT_DEFER_CAP_BYTES
        );
    }

    /// A `TAGURU_WAL_MAX_BYTES` below `2 * DEFAULT_DEFER_CAP_BYTES`
    /// used to let the deferred reset outgrow the WAL's own write-cap
    /// backstop, refusing writes with a message that blames a failing
    /// flush that never happened (#562 item 6). The deferral budget
    /// must stay strictly under the ceiling it shares the log with.
    #[test]
    fn defer_cap_shrinks_to_half_a_tight_wal_ceiling() {
        let progress = ShipProgress::new(10 * 1024 * 1024);
        assert_eq!(progress.defer_cap_bytes, 5 * 1024 * 1024);
        assert!(progress.defer_cap_bytes < DEFAULT_DEFER_CAP_BYTES);

        // `allows_reset` itself, not just the stored field: an
        // unshipped lane (nothing in `lanes` for this path) defers
        // below the cap and proceeds at or past it — the integer
        // division and the `>=` boundary both land where computed.
        let log = FsPath::new("/data/x.wal.jsonl");
        assert!(
            !progress.allows_reset(log, Incarnation::default(), 1, 5 * 1024 * 1024 - 1),
            "one byte under the cap must still defer"
        );
        assert!(
            progress.allows_reset(log, Incarnation::default(), 1, 5 * 1024 * 1024),
            "at the cap must proceed"
        );
    }

    #[test]
    fn a_file_stays_the_same_while_it_grows_but_not_when_another_takes_its_name() {
        let dir = std::env::temp_dir().join(format!("taguru-same-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let [path, other] = ["log", "other"].map(|name| dir.join(name));
        let sig = || FileSig::of(&std::fs::metadata(&path).unwrap());
        std::fs::write(&path, b"one").unwrap();
        let first = sig();
        std::fs::write(&path, b"one and more").unwrap();
        assert!(first.is_same_file(sig()));

        std::fs::write(&other, b"one").unwrap();
        std::fs::rename(&other, &path).unwrap();
        assert!(!first.is_same_file(sig()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
