//! Object naming, the local replication record, and the manifest
//! format: everything about identifying and describing what ships,
//! without touching the store itself.

use super::*;

pub(super) const FENCE_PREFIX: &str = "fence";
pub(super) const COMPLETE_MARKER: &str = "complete";
pub(crate) const HEARTBEAT_MARKER: &str = "heartbeat";
pub(crate) const RETIRED_MARKER: &str = "retired";

/// How often a live shipper refreshes `gen-{N}/heartbeat`. The object's
/// `last_modified` is what a later claimant's takeover guard reads to
/// ask "is this generation's writer still alive?" — pure ergonomics,
/// not correctness (the fence stays the only mutual-exclusion
/// primitive), so a coarse cadence is fine and keeps the idle-time
/// PUT rate negligible.
pub(super) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

/// How recently a generation must have shown life (its fence claim or
/// its last heartbeat) for the takeover guard to demand explicit
/// intent. Wider than the heartbeat cadence by 5× so a paused-but-live
/// writer (GC, a stalled node) is not casually deposed at the first
/// missed beat.
pub(crate) const TAKEOVER_GRACE: Duration = Duration::from_secs(300);

/// The local file remembering this data directory's relationship with
/// the bucket: which generation its writer last claimed, and — when
/// the directory was materialized FROM the bucket — which generation
/// it hydrated from (the cache-mode marker `crate::hydrate` keys on).
/// Never shipped (see [`classify`]): it describes the local replica of
/// the relationship, not the data.
///
/// Both `crate::hydrate`'s boot-time restore and the replica tailer
/// (`replica::Tailer::poll_once`, after a successful generation
/// switch) write this. The `taguru restore` CLI (`restore::run`)
/// never does — it materializes
/// an independent directory with no promise of ever booting against
/// this bucket again, so there is no cache relationship to record
/// (see `restore::run`'s own doc for the full reasoning).
pub(crate) const REPLICATION_RECORD: &str = ".taguru.replication";

/// What [`REPLICATION_RECORD`] holds.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ReplicationRecord {
    /// The bucket URL the record speaks about — a directory re-pointed
    /// at a different bucket must not inherit the old bucket's
    /// generation arithmetic.
    pub(crate) url: String,
    /// The generation this directory's writer last claimed; `None`
    /// between a hydration creating the directory and its first claim.
    pub(crate) claimed_generation: Option<u64>,
    /// The `claim_id` of the fence object that made `claimed_generation`.
    /// Absent: an older version recorded the claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) claim_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) claims_since: Option<u64>,
    /// Present iff the directory began life as a materialization of
    /// the bucket — from this generation. A directory carrying this is
    /// a CACHE of the bucket lineage: any boot that can prove neither
    /// that it is the lineage's own newest writer nor that the lineage
    /// is unchanged since re-verifies local files against the bucket
    /// instead of trusting them (see `crate::hydrate`).
    #[serde(default)]
    pub(crate) hydrated_from: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) hydrated_manifest: Option<ContentDigest>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) hydration_landed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pending_claim: Option<PendingClaim>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PendingClaim {
    pub(crate) url: String,
    pub(crate) id: String,
    pub(crate) first_bid: u64,
    /// The bid was made by a boot that had not served yet, so no write
    /// was accepted under it. Absent: the server was already serving.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) before_serving: bool,
}

impl ReplicationRecord {
    pub(crate) fn of_no_bucket() -> Self {
        Self {
            url: String::new(),
            claimed_generation: None,
            claim_id: None,
            claims_since: None,
            hydrated_from: None,
            hydrated_manifest: None,
            hydration_landed: false,
            pending_claim: None,
        }
    }

    pub(crate) fn with_claim(&self, url: &str, generation: u64) -> Self {
        let known = if self.url == url {
            self.clone()
        } else {
            Self::of_no_bucket()
        };
        let claims_since = known
            .claimed_generation
            .filter(|claimed| claimed + 1 == generation)
            .map_or(generation, |claimed| known.claims_since.unwrap_or(claimed));
        let claim_id = self
            .pending_claim
            .as_ref()
            .filter(|bid| bid.url == url)
            .map(|bid| bid.id.clone());
        Self {
            url: url.to_string(),
            claimed_generation: Some(generation),
            claim_id,
            claims_since: Some(claims_since),
            pending_claim: None,
            ..known
        }
    }

    pub(crate) fn marks_bucket_cache(&self) -> bool {
        let hydrated_once = self.hydrated_from.is_some();
        let never_claimed = self.claimed_generation.is_none();
        hydrated_once || never_claimed
    }

    pub(crate) fn bids_before_serving(&self, url: &str) -> bool {
        self.pending_claim
            .as_ref()
            .is_some_and(|pending| pending.url == url && pending.before_serving)
    }

    pub(crate) fn holds_a_hydration(&self) -> bool {
        self.hydrated_from.is_some() && (self.hydration_landed || self.claimed_generation.is_some())
    }

    /// This record for a directory that takes writes while no claim of its
    /// own covers them.
    pub(crate) fn serving_unclaimed(&self, url: &str) -> Self {
        let bid = self.pending_claim.clone().filter(|bid| bid.url == url);
        let bid = bid.unwrap_or_else(|| PendingClaim {
            url: url.to_string(),
            id: uuid::Uuid::new_v4().to_string(),
            first_bid: self
                .claimed_generation
                .max(self.hydrated_from)
                .map_or(0, |known| known + 1),
            before_serving: false,
        });
        Self {
            pending_claim: Some(PendingClaim {
                before_serving: false,
                ..bid
            }),
            ..self.clone()
        }
    }

    fn written_without_a_bucket(&self) -> Self {
        let bid = self.pending_claim.as_ref();
        self.serving_unclaimed(bid.map_or(&self.url, |bid| &bid.url))
    }

    pub(crate) fn may_hold_unshipped_writes(&self, url: &str) -> bool {
        self.has_served_unclaimed(url) || self.claimed_generation.is_some()
    }

    pub(crate) fn has_served_unclaimed(&self, url: &str) -> bool {
        self.url == url
            && self
                .pending_claim
                .as_ref()
                .is_some_and(|pending| !pending.before_serving)
    }

    pub(crate) fn names_landed_hydration(&self, generation: u64, manifest: &Manifest) -> bool {
        self.hydration_landed
            && self.hydrated_from == Some(generation)
            && self.hydrated_manifest == Some(manifest.digest())
    }

    pub(crate) fn is_superseded_writer(&self, newest_generation: u64, claim_is_lost: bool) -> bool {
        self.hydrated_from.is_none()
            && self.claimed_generation.is_some_and(|claimed| {
                claimed < newest_generation || (claimed == newest_generation && claim_is_lost)
            })
    }
}

/// Reads the replication record, distinguishing "never written"
/// (`Ok(None)` — the pre-#128 posture, a normal state) from "written
/// but unreadable" (`Err`). The distinction is load-bearing: this
/// record is what marks a directory as a CACHE of the bucket lineage,
/// so treating a corrupt record as absent would boot a possibly
/// half-hydrated cache as independent local truth — every `context` not
/// yet localized would silently vanish from the registry, and the
/// claim that follows would fork the lineage. Boot paths refuse the
/// error; best-effort readers degrade explicitly at their call site.
pub(crate) fn read_replication_record(data_dir: &FsPath) -> io::Result<Option<ReplicationRecord>> {
    let path = data_dir.join(REPLICATION_RECORD);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("reading {}: {error}", path.display()),
            ));
        }
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} exists but cannot be parsed ({error}) — this directory may be a \
                 cache of the bucket lineage, and guessing would either hide every \
                 not-yet-hydrated context or fork the lineage. Restore the record, or \
                 delete it to declare local disk the independent truth",
                path.display()
            ),
        )
    })
}

pub(crate) fn write_replication_record(
    data_dir: &FsPath,
    record: &ReplicationRecord,
) -> io::Result<()> {
    crate::storage::write_atomic(
        &data_dir.join(REPLICATION_RECORD),
        &serde_json::to_vec(record).expect("no unserializable field"),
    )
}

#[derive(Debug)]
pub(crate) struct UnshippedWrites {
    data_dir: PathBuf,
    is_recorded: Mutex<bool>,
}

impl UnshippedWrites {
    pub(crate) fn of_a_server_without_a_bucket(data_dir: &FsPath) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
            is_recorded: Mutex::new(false),
        }
    }

    pub(crate) fn none_to_record(data_dir: &FsPath) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
            is_recorded: Mutex::new(true),
        }
    }

    pub(crate) fn record(&self) -> io::Result<()> {
        let mut is_recorded = self.is_recorded.lock();
        if !*is_recorded {
            record_unshipped_write(&self.data_dir).map_err(|error| {
                let message = format!("could not update {REPLICATION_RECORD}: {error}");
                io::Error::new(error.kind(), message)
            })?;
            *is_recorded = true;
        }
        Ok(())
    }
}

pub(crate) fn record_unshipped_write(data_dir: &FsPath) -> io::Result<()> {
    match read_replication_record(data_dir) {
        Ok(Some(record)) => write_replication_record(data_dir, &record.written_without_a_bucket()),
        Ok(None) => Ok(()),
        // The replication boot refuses such a record; without a bucket
        // nothing reads it.
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn forget_landed_hydration(data_dir: &FsPath) -> io::Result<()> {
    match read_replication_record(data_dir)? {
        Some(record) if record.hydration_landed => write_replication_record(
            data_dir,
            &ReplicationRecord {
                hydration_landed: false,
                ..record
            },
        ),
        _ => Ok(()),
    }
}

/// What `gen-{N}/complete` holds since issue #128: the exact state a
/// restore yields, so a reader can verify every downloaded byte and decide
/// whether a LOCAL file already matches without downloading anything.
/// The marker's existence still means what it always did — this
/// generation restores whole — but an empty (pre-manifest) marker now
/// names a generation from before #128, which `restore_into` refuses
/// rather than reconstructing by listing.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Manifest {
    pub(crate) generation: u64,
    /// Published files: name → exactly the bytes a restore yields.
    pub(crate) files: BTreeMap<String, ManifestFile>,
    /// Log lanes: name → the newest series and its concatenated
    /// extent (every segment in order, as one byte string).
    pub(crate) lanes: BTreeMap<String, ManifestLane>,
    /// The stems of contexts the writer cannot ship at the moment, and
    /// since when (seconds since the epoch, writer's clock). What `files`
    /// and `lanes` hold of them is an older state, or nothing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) held_back: BTreeMap<String, u64>,
}

impl Manifest {
    /// Identifies what a restore yields. `held_back` is left out: it does
    /// not change those bytes, and versions that do not know the field
    /// have to arrive at the same digest.
    pub(crate) fn digest(&self) -> ContentDigest {
        let content = Self {
            held_back: BTreeMap::new(),
            ..self.clone()
        };
        let bytes = serde_json::to_vec(&content).expect("no unserializable field");
        ContentDigest(crate::sha256::sha256(&bytes))
    }

    /// What the manifest holds of the given stems.
    pub(super) fn only(&self, is_wanted: impl Fn(&str) -> bool) -> Self {
        let of_wanted = |name: &String| is_wanted(family_stem(name));
        Self {
            generation: self.generation,
            files: (self.files.iter())
                .filter(|(name, _)| of_wanted(name))
                .map(|(name, file)| (name.clone(), *file))
                .collect(),
            lanes: (self.lanes.iter())
                .filter(|(name, _)| of_wanted(name))
                .map(|(name, lane)| (name.clone(), *lane))
                .collect(),
            held_back: (self.held_back.iter())
                .filter(|(stem, _)| is_wanted(stem))
                .map(|(stem, since)| (stem.clone(), *since))
                .collect(),
        }
    }

    pub(crate) fn warn_of_held_back_contexts(&self) {
        for (stem, since) in &self.held_back {
            let left_out = !self.files.keys().any(|name| family_stem(name) == stem);
            tracing::warn!(
                context_id = stem,
                since_epoch_secs = since,
                left_out,
                "the writer could not ship this context: the bucket holds an older state of \
                 it, or nothing if left_out"
            );
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ManifestFile {
    pub(crate) len: u64,
    pub(crate) crc: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sha256: Option<ContentDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) upload: Option<u64>,
    #[serde(skip)]
    pub(crate) snapshot_seq: Option<u64>,
    #[serde(skip)]
    pub(crate) incarnation: Incarnation,
}

const CRC_OF_ANY_BYTES_ENDING_IN_THEIR_OWN_CRC: u32 = 0x4867_4BC7;

impl ManifestFile {
    pub(crate) fn of(bytes: &[u8]) -> Self {
        Self {
            len: bytes.len() as u64,
            crc: crate::crc32c::crc32c(bytes),
            sha256: Some(ContentDigest(crate::sha256::sha256(bytes))),
            upload: None,
            snapshot_seq: None,
            incarnation: Incarnation::default(),
        }
    }

    pub(crate) fn key(&self, generation_root: &StorePath, name: &str) -> StorePath {
        let by_name = generation_root.clone().join("files").join(name);
        match self.upload {
            Some(upload) => by_name.join(format!("{upload:010}")),
            None => by_name,
        }
    }

    pub(crate) fn identifies_content(&self) -> bool {
        self.sha256.is_some() || self.crc != CRC_OF_ANY_BYTES_ENDING_IN_THEIR_OWN_CRC
    }

    pub(crate) fn is_same_content(&self, other: &Self) -> bool {
        let both_digested = self.sha256.is_some() && other.sha256.is_some();
        let crc_tells = self.crc != CRC_OF_ANY_BYTES_ENDING_IN_THEIR_OWN_CRC;
        (both_digested || crc_tells) && self.is_consistent_with(other)
    }

    pub(crate) fn is_consistent_with(&self, other: &Self) -> bool {
        let digests_agree = match (self.sha256, other.sha256) {
            (Some(ours), Some(theirs)) => ours == theirs,
            _ => true,
        };
        self.len == other.len && self.crc == other.crc && digests_agree
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(into = "String", try_from = "String")]
pub(crate) struct ContentDigest([u8; 32]);

impl From<ContentDigest> for String {
    fn from(digest: ContentDigest) -> Self {
        crate::sha256::hex(&digest.0)
    }
}

impl TryFrom<String> for ContentDigest {
    type Error = String;

    fn try_from(hex: String) -> Result<Self, Self::Error> {
        let mut digest = [0u8; 32];
        if hex.len() != 2 * digest.len() || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!("{hex:?} is not a SHA-256 digest"));
        }
        for (index, byte) in digest.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[2 * index..2 * index + 2], 16)
                .map_err(|error| error.to_string())?;
        }
        Ok(Self(digest))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ManifestLane {
    pub(crate) series: u64,
    pub(crate) segments: u64,
    /// Length and CRC-32C of the series' segments concatenated in
    /// order — the same prefix arithmetic the shipping cursor keeps,
    /// so a local log whose prefix matches IS the shipped stream.
    pub(crate) len: u64,
    pub(crate) crc: u32,
    /// Highest record seq shipped in the series.
    pub(crate) seq: u64,
    #[serde(skip)]
    pub(crate) incarnation: Incarnation,
}

impl ManifestLane {
    pub(super) fn is_prefix_of(&self, log: &[u8]) -> bool {
        usize::try_from(self.len)
            .ok()
            .and_then(|len| log.get(..len))
            .is_some_and(|prefix| crate::crc32c::crc32c(prefix) == self.crc)
    }
}

/// Fixed-width decimal so lexicographic object listing IS numeric
/// ordering — restore sorts names, never parses to sort.
pub(crate) fn fence_key(root: &StorePath, generation: u64) -> StorePath {
    root.clone()
        .join(FENCE_PREFIX)
        .join(format!("{generation:020}"))
}

pub(crate) fn gen_root(root: &StorePath, generation: u64) -> StorePath {
    root.clone().join(format!("gen-{generation:020}"))
}

/// The generation's `complete` key — the manifest object a replica
/// polls (its store-clock `last_modified` is the cheap "anything
/// new?" probe).
pub(crate) fn complete_key(generation_root: &StorePath) -> StorePath {
    generation_root.clone().join(COMPLETE_MARKER)
}

pub(super) fn lane_prefix(generation_root: &StorePath, name: &str) -> StorePath {
    generation_root.clone().join("wal").join(name)
}

pub(crate) fn segment_name(series: u64, seg: u64) -> String {
    format!("{series:010}-{seg:010}.jsonl")
}

/// What a fence object says. The claim is the object's existence — the
/// body exists for operators (`who took the bucket from me?`), for a
/// claimant whose local record does not name the claim yet (`claim_id`,
/// matched against [`PendingClaim`]), and as the future home of lease
/// fields (a TTL), so automation could be layered on without changing
/// the medium. Liveness already lives beside it as `gen-{N}/heartbeat`,
/// feeding the takeover guard (`crate::hydrate`) — ergonomics,
/// deliberately not lease semantics.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct FenceBody {
    pub(super) generation: u64,
    pub(super) holder: String,
    pub(super) claimed_at_epoch_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) claim_id: Option<String>,
}

/// The names a directory scan sorts every entry into. Only shapes the
/// shipper understands leave the machine: an unknown file would be
/// shipped as opaque bytes just fine, but restore fidelity is easier
/// to reason about when the shipped set is exactly the family the
/// server itself reads, and staging litter (`*.tmp{N}`) must never
/// ship at all — those names are mid-write by definition.
pub(super) fn classify(name: &str) -> EntryKind {
    if name == ".taguru.lock" || name == REPLICATION_RECORD {
        return EntryKind::Skip;
    }
    // `staging_path` builds `{final}.tmp{pid}-{nonce}` names; matching
    // the exact shape through storage's own predicate (not just ".tmp")
    // keeps a hypothetical user file named exactly "x.tmp" shippable
    // while excluding every stager. The previous inline check here
    // required all-digits after "tmp" and so MISSED the hyphenated
    // names `staging_path` actually builds: a flush racing a ship cycle
    // put `{stem}.tmp{pid}-{nonce}` into the manifest, the rename then
    // dropped the object from the next cycle, and a replica hydrating
    // from the stale manifest refused to boot on the vanished object.
    if let Some(extension) = FsPath::new(name).extension().and_then(|e| e.to_str())
        && (crate::storage::is_staging_extension(extension)
            || extension == crate::registry::HYDRATING_MARKER_EXTENSION)
    {
        return EntryKind::Skip;
    }
    if name.ends_with(".wal.jsonl") {
        return EntryKind::LogLane;
    }
    EntryKind::Published
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum EntryKind {
    Published,
    LogLane,
    Skip,
}

/// The lane's parent snapshot: the file whose watermark makes a series
/// restart safe to restore from (uploaded BEFORE the new series — see
/// the module doc). The passage suffix is checked first because both
/// lanes end in `.wal.jsonl`.
pub(crate) fn parent_snapshot_of(lane_name: &str) -> Option<String> {
    if let Some(stem) = lane_name.strip_suffix(".passages.wal.jsonl") {
        return Some(format!("{stem}.passages.bin"));
    }
    lane_name
        .strip_suffix(".wal.jsonl")
        .map(|stem| format!("{stem}.ctx"))
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SchemaPair {
    pub(super) image: String,
    pub(super) sidecar: String,
    pub(super) schema: String,
}

impl SchemaPair {
    pub(super) fn containing(name: &str) -> Option<Self> {
        let stem = name
            .strip_suffix(".meta.json")
            .or_else(|| name.strip_suffix(".schema.json"))?;
        Some(Self {
            image: format!("{stem}.ctx"),
            sidecar: format!("{stem}.meta.json"),
            schema: format!("{stem}.schema.json"),
        })
    }
}

pub(crate) fn family_stem(name: &str) -> &str {
    name.split_once('.').map_or(name, |(stem, _)| stem)
}

pub(super) fn is_rebuildable(name: &str) -> bool {
    [".bm25.bin", ".vectors.bin", ".pvectors.bin"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

/// The stem a lane's file name derives from — the passage suffix
/// checked first because both lanes end in `.wal.jsonl`, same as
/// [`parent_snapshot_of`]. Shared by [`lane_metric_labels`] (which
/// decodes the stem further into a display name) and the replica
/// tailer (which needs the raw stem itself, to key its per-poll
/// `failed` set against `ensure_context`'s own stem-keyed errors), so
/// the two can never drift on which suffixes count (issue #619).
pub(crate) fn lane_stem(lane_name: &str) -> &str {
    lane_name
        .strip_suffix(".passages.wal.jsonl")
        .or_else(|| lane_name.strip_suffix(".wal.jsonl"))
        .unwrap_or(lane_name)
}

pub(super) fn seq_in_snapshot(name: &str, bytes: &[u8]) -> Option<u64> {
    if name.ends_with(".passages.bin") {
        crate::passages::watermark_in_header(bytes)
    } else if name.ends_with(".ctx") {
        taguru::context::Context::applied_seq_of_image(bytes).ok()
    } else {
        None
    }
}

pub(super) fn is_passage_log(lane_name: &str) -> bool {
    lane_name.ends_with(".passages.wal.jsonl")
}

pub(super) fn lane_kind(lane_name: &str) -> &'static str {
    if is_passage_log(lane_name) {
        "passages"
    } else {
        "graph"
    }
}

/// The per-lane label pair the lag metric carries: the `context`'s
/// display name — resolved through the registry, since the stem is
/// the id and no longer encodes it (ADR 0045) — plus which lane. The
/// replica's lag rows reuse it so the two vocabularies cannot drift.
pub(crate) fn lane_metric_labels(
    state: &crate::registry::AppState,
    lane_name: &str,
) -> (String, &'static str) {
    (
        state.name_of_stem(lane_stem(lane_name)),
        lane_kind(lane_name),
    )
}
