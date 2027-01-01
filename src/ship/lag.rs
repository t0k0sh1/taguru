use super::naming::{is_passage_log, lane_kind};
use super::shipper::is_not_whole;
use super::*;
use crate::registry::Busy;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

const FIRST_LOOK_BACK: u64 = 64 * 1024;

const LOCK_PATIENCE: Duration = Duration::from_millis(200);

const LAG_REFRESH: Duration = Duration::from_secs(1);

const FIRST_ANSWER_PATIENCE: Duration = Duration::from_secs(5);

pub(super) struct LagMeter {
    data_dir: PathBuf,
    state: AppState,
    hydration: Option<Arc<crate::hydrate::Hydrator>>,
    baseline: Option<Manifest>,
    lanes_sent: BTreeMap<String, Vec<ManifestLane>>,
    has_landed: bool,
    first_answer_due: Option<Instant>,
    lanes: BTreeMap<String, LaneLag>,
    before_cycle: Option<BeforeCycle>,
}

#[derive(Clone)]
struct LaneLag {
    context: String,
    incarnation: Incarnation,
    created: Option<SystemTime>,
    sig: FileSig,
    last_record: Option<LastRecord>,
    newest_seq: Option<u64>,
    shipped_seq: Option<u64>,
    pending_since: Option<Instant>,
}

struct BeforeCycle {
    at: Instant,
    lanes: BTreeMap<String, LaneLag>,
}

impl LaneLag {
    fn is_of_same_log(
        &self,
        incarnation: Incarnation,
        created: Option<SystemTime>,
        sig: FileSig,
    ) -> bool {
        self.incarnation == incarnation && self.created == created && self.sig.is_same_file(sig)
    }
}

enum Progress {
    ReadFromBucket(Manifest),
    BucketUnreadable,
    Sent(Manifest),
    Landed(Manifest),
    Published { name: String, seq: u64 },
}

/// The shipper's side of the [`LagMeter`]: hands over what was shipped
/// without waiting for a measurement that is under way.
#[derive(Clone)]
pub(super) struct LagReporter {
    meter: Arc<Mutex<LagMeter>>,
    progress: Arc<Mutex<Vec<Progress>>>,
}

impl LagReporter {
    pub(super) fn new(meter: LagMeter) -> Self {
        Self {
            meter: Arc::new(Mutex::new(meter)),
            progress: Arc::default(),
        }
    }

    /// Takes what a restore would yield now as shipped, until a manifest
    /// of this writer lands. Returns whether the bucket could be read.
    pub(super) async fn read_baseline(&self, store: &dyn ObjectStore, root: &StorePath) -> bool {
        let baseline = newest_complete_manifest(store, root).await;
        let is_read = baseline.is_ok();
        self.progress.lock().push(match baseline {
            Ok(manifest) => Progress::ReadFromBucket(manifest),
            Err(error) => {
                tracing::debug!(%error, "the replication lag has no manifest to compare with");
                Progress::BucketUnreadable
            }
        });
        self.refresh().await;
        is_read
    }

    pub(super) fn note_sent(&self, manifest: Manifest) {
        self.progress.lock().push(Progress::Sent(manifest));
    }

    pub(super) fn note_landed(&self, manifest: Manifest) {
        self.progress.lock().push(Progress::Landed(manifest));
    }

    pub(super) fn note_published(&self, name: &str, seq: u64) {
        let name = name.to_string();
        self.progress.lock().push(Progress::Published { name, seq });
    }

    pub(super) async fn start_cycle(&self) {
        self.off_the_runtime(LagMeter::start_cycle).await;
    }

    pub(super) async fn finish_cycle(&self) {
        self.off_the_runtime(LagMeter::finish_cycle).await;
    }

    pub(super) async fn refresh(&self) {
        self.off_the_runtime(LagMeter::refresh).await;
    }

    pub(super) async fn keep_refreshing(&self) {
        loop {
            tokio::time::sleep(LAG_REFRESH).await;
            self.refresh().await;
        }
    }

    async fn off_the_runtime(&self, measure: impl FnOnce(&mut LagMeter) + Send + 'static) {
        let Self { meter, progress } = self.clone();
        let measured = tokio::task::spawn_blocking(move || {
            let mut meter = meter.lock();
            let progress = std::mem::take(&mut *progress.lock());
            meter.follow(progress);
            measure(&mut meter);
        });
        if let Err(error) = measured.await {
            tracing::warn!(%error, "the replication lag could not be measured");
        }
    }
}

async fn newest_complete_manifest(
    store: &dyn ObjectStore,
    root: &StorePath,
) -> io::Result<Manifest> {
    let read = async {
        let generation = newest_complete_generation(store, root).await?;
        read_manifest(store, &gen_root(root, generation)).await
    };
    match read.await {
        Ok(manifest) => Ok(manifest.unwrap_or_default()),
        Err(error) if is_not_whole(&error) => Ok(Manifest::default()),
        Err(error) => Err(error),
    }
}

impl LagMeter {
    pub(super) fn new(
        data_dir: PathBuf,
        state: AppState,
        hydration: Option<Arc<crate::hydrate::Hydrator>>,
    ) -> Self {
        let awaits_an_answer = hydration.is_none();
        Self {
            data_dir,
            state,
            hydration,
            baseline: None,
            lanes_sent: BTreeMap::new(),
            has_landed: false,
            first_answer_due: awaits_an_answer.then(|| Instant::now() + FIRST_ANSWER_PATIENCE),
            lanes: BTreeMap::new(),
            before_cycle: None,
        }
    }

    fn follow(&mut self, progress: Vec<Progress>) {
        for step in progress {
            match step {
                Progress::ReadFromBucket(read) if !self.has_landed => {
                    let read = self.with_the_incarnations_of_the_lanes_sent(read);
                    self.start_over_from(read);
                }
                Progress::ReadFromBucket(_) => {}
                Progress::BucketUnreadable => self.first_answer_due = None,
                Progress::Sent(manifest) if !self.has_landed => self.remember_lanes_of(manifest),
                Progress::Sent(_) => {}
                Progress::Landed(manifest) if self.has_landed => self.go_on_from(manifest),
                Progress::Landed(manifest) => {
                    self.has_landed = true;
                    self.lanes_sent.clear();
                    self.start_over_from(manifest);
                }
                Progress::Published { name, seq } => self.settle(&name, seq),
            }
        }
    }

    fn remember_lanes_of(&mut self, sent: Manifest) {
        for (name, lane) in sent.lanes {
            let lanes = self.lanes_sent.entry(name).or_default();
            if !lanes.contains(&lane) {
                lanes.push(lane);
            }
        }
    }

    fn with_the_incarnations_of_the_lanes_sent(&self, mut read: Manifest) -> Manifest {
        for (name, lane) in &mut read.lanes {
            let extent = |it: &ManifestLane| (it.len, it.crc, it.seq);
            let mut sent = self.lanes_sent.get(name).into_iter().flatten();
            if let Some(sent) = sent.rfind(|sent| extent(sent) == extent(lane)) {
                lane.incarnation = sent.incarnation;
            }
        }
        read
    }

    fn start_over_from(&mut self, baseline: Manifest) {
        self.baseline = Some(baseline);
        self.first_answer_due = None;
        let mut lanes = std::mem::take(&mut self.lanes);
        for (name, lane) in &mut lanes {
            if self.seq_in_baseline(name, lane.incarnation).is_some() {
                lane.shipped_seq = None;
            }
        }
        self.lanes = lanes;
    }

    fn go_on_from(&mut self, landed: Manifest) {
        let mut lanes = std::mem::take(&mut self.lanes);
        let former = self.baseline.replace(landed);
        for (name, lane) in &mut lanes {
            let before = former.as_ref().and_then(|it| snapshot_in(it, name));
            let now = self.snapshot_in_baseline(name);
            if now.is_some() && now != before {
                lane.shipped_seq = None;
            }
        }
        self.lanes = lanes;
    }

    fn refresh(&mut self) {
        let mut names: BTreeSet<String> = self.lanes.keys().cloned().collect();
        names.extend(self.logs_on_disk().unwrap_or_default());
        let deadline = Instant::now() + LOCK_PATIENCE;
        let is_shown = self
            .first_answer_due
            .is_none_or(|due| Instant::now() >= due);
        for name in names {
            match self.measure(&name, deadline) {
                Ok(lane) => {
                    self.lanes.insert(name.clone(), lane);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    self.lanes.remove(&name);
                    let metrics = self.state.metrics();
                    metrics.forget_replication_lane(lane_stem(&name), lane_kind(&name));
                }
                Err(_) => {}
            }
            if let Some(lane) = self.lanes.get(&name).filter(|_| is_shown) {
                self.report(&name, lane);
            }
        }
    }

    fn start_cycle(&mut self) {
        self.refresh();
        self.before_cycle = Some(BeforeCycle {
            at: Instant::now(),
            lanes: self.lanes.clone(),
        });
    }

    fn finish_cycle(&mut self) {
        self.before_cycle = None;
        self.refresh();
    }

    /// Everything acknowledged before a cycle read the first file is in
    /// the bucket once the cycle has shipped the log and a manifest names
    /// it: in the segments of the log, or in the snapshot that emptied
    /// the log.
    fn settle(&mut self, name: &str, uploaded_seq: u64) {
        let (Some(before), Some(lane)) = (&self.before_cycle, self.lanes.get_mut(name)) else {
            return;
        };
        let earlier = before.lanes.get(name);
        if let Some(earlier) =
            earlier.filter(|it| it.is_of_same_log(lane.incarnation, lane.created, lane.sig))
        {
            let uploaded_seq = Some(uploaded_seq).filter(|&seq| seq > 0);
            let acknowledged = self.state.newest_acknowledged_seq(
                lane_stem(name),
                is_passage_log(name),
                uploaded_seq,
                Instant::now(),
            );
            let uploaded_seq = uploaded_seq.and_then(|_| acknowledged.ok().flatten());
            lane.shipped_seq = earlier.newest_seq.max(uploaded_seq);
            lane.pending_since = lane.pending_since.map(|since| since.max(before.at));
        }
    }

    fn logs_on_disk(&self) -> io::Result<Vec<String>> {
        let mut logs = Vec::new();
        for entry in std::fs::read_dir(&self.data_dir)? {
            let name = entry?.file_name().into_string();
            logs.extend(
                name.into_iter()
                    .filter(|it| classify(it) == EntryKind::LogLane),
            );
        }
        Ok(logs)
    }

    fn report(&self, name: &str, lane: &LaneLag) {
        let newest_seq = lane.newest_seq.unwrap_or(0);
        let behind = newest_seq.saturating_sub(lane.shipped_seq.unwrap_or(0));
        let age_secs = lane.pending_since.map_or(0, |it| it.elapsed().as_secs());
        self.state.metrics().note_replication_lane(
            lane_stem(name),
            &lane.context,
            lane_kind(name),
            behind,
            age_secs,
        );
    }

    fn measure(&self, name: &str, deadline: Instant) -> io::Result<LaneLag> {
        let path = self.data_dir.join(name);
        let incarnation = self.state.incarnation_of(lane_stem(name));
        let metadata = std::fs::metadata(&path)?;
        let created = metadata.created().ok();
        let sig = FileSig::of(&metadata);
        let known = self.lanes.get(name);
        let earlier = known.filter(|it| it.is_of_same_log(incarnation, created, sig));
        let unchanged = earlier.filter(|it| it.sig == sig);
        let former = earlier.and_then(|it| it.last_record);
        let (last_record, has_only_grown) = match unchanged {
            Some(_) => (former, true),
            None => {
                let mut log = File::open(&path)?;
                let has_only_grown = match former {
                    Some(former) => former.is_still_in(&mut log)?,
                    None => false,
                };
                (last_record_of(&mut log)?, has_only_grown)
            }
        };
        let newest_in_log = last_record.map(|it| it.seq);
        let newest_before = earlier.and_then(|it| it.newest_seq);
        let acknowledged = self.state.newest_acknowledged_seq(
            lane_stem(name),
            is_passage_log(name),
            newest_in_log,
            deadline,
        );
        let newest_acknowledged = acknowledged.as_ref().ok().copied().flatten();
        let newest_seq = match acknowledged {
            Ok(newest) => newest.or(newest_before),
            Err(Busy) => newest_before.or(newest_in_log),
        };
        let shipped_seq = match earlier.and_then(|it| it.shipped_seq) {
            Some(shipped_seq) if has_only_grown => Some(shipped_seq),
            known => self
                .shipped_seq_of_records(name, incarnation, &std::fs::read(&path)?, known)
                .or(newest_seq),
        };
        let is_of_a_deleted_log = self.has_landed
            && last_record.is_none()
            && newest_acknowledged.is_some_and(|newest| Some(newest) < shipped_seq);
        let shipped_seq = if is_of_a_deleted_log {
            Some(0)
        } else {
            shipped_seq
        };
        let still_pending = earlier.filter(|it| it.newest_seq > shipped_seq);
        let pending_since = still_pending.and_then(|it| it.pending_since);
        let context = self.state.name_unless_busy(lane_stem(name), deadline);
        let context = context.or_else(|| Some(known?.context.clone()));
        Ok(LaneLag {
            context: context.unwrap_or_else(|| lane_stem(name).to_string()),
            incarnation,
            created,
            sig,
            last_record,
            newest_seq,
            shipped_seq,
            pending_since: (newest_seq > shipped_seq)
                .then(|| pending_since.unwrap_or_else(Instant::now)),
        })
    }

    fn shipped_seq_of_records(
        &self,
        name: &str,
        incarnation: Incarnation,
        log: &[u8],
        known: Option<u64>,
    ) -> Option<u64> {
        let before_the_log = oldest_seq(log).map(|oldest| oldest.saturating_sub(1));
        if known.is_some_and(|known| before_the_log.is_none_or(|before| before >= known)) {
            return known;
        }
        let lane = self.baseline_lane(name);
        let lane = lane.filter(|lane| !incarnation.is_created_after(lane.incarnation));
        let has_all_of_the_lane = lane.is_some_and(|lane| lane.is_prefix_of(log));
        let shipped_seq = match self.seq_in_baseline(name, incarnation) {
            _ if has_all_of_the_lane => lane.map(|lane| lane.seq),
            Some(seq) => Some(before_the_log.map_or(seq, |before| before.min(seq))),
            None => before_the_log,
        };
        shipped_seq.into_iter().chain(known).min()
    }

    fn baseline_lane(&self, name: &str) -> Option<ManifestLane> {
        let lane = match &self.baseline {
            Some(baseline) => baseline.lanes.get(name).copied(),
            None => self.hydration.as_ref()?.shipped_lane(name),
        };
        lane.filter(|lane| lane.seq > 0)
    }

    fn seq_in_baseline(&self, name: &str, incarnation: Incarnation) -> Option<u64> {
        if let Some(lane) = self.baseline_lane(name) {
            let is_of_this_log = lane.incarnation == incarnation;
            return Some(if is_of_this_log { lane.seq } else { 0 });
        }
        if self.baseline.is_none() {
            let has_shipped_nothing = incarnation.is_created_after(Incarnation::default());
            return has_shipped_nothing.then_some(0);
        }
        match self.snapshot_in_baseline(name) {
            Some(snapshot) if snapshot.incarnation == incarnation => snapshot.snapshot_seq,
            _ => Some(0),
        }
    }

    fn snapshot_in_baseline(&self, name: &str) -> Option<&ManifestFile> {
        snapshot_in(self.baseline.as_ref()?, name)
    }
}

fn snapshot_in<'a>(manifest: &'a Manifest, name: &str) -> Option<&'a ManifestFile> {
    let snapshot = parent_snapshot_of(name).expect("lane names always carry a wal suffix");
    manifest.files.get(&snapshot)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LastRecord {
    seq: u64,
    start: u64,
    len: u64,
    crc: u32,
}

impl LastRecord {
    fn is_still_in(self, log: &mut File) -> io::Result<bool> {
        let line = read_range(log, self.start, self.len)?;
        Ok(line.len() as u64 == self.len && crate::crc32c::crc32c(&line) == self.crc)
    }
}

fn read_range(log: &mut File, start: u64, len: u64) -> io::Result<Vec<u8>> {
    log.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    log.take(len).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn seq_of_line(line: &[u8]) -> Option<u64> {
    #[derive(serde::Deserialize)]
    struct SeqOnly {
        seq: u64,
    }
    let line = line.strip_suffix(b"\n")?;
    let record: SeqOnly = serde_json::from_slice(line).ok()?;
    Some(record.seq)
}

fn oldest_seq(log: &[u8]) -> Option<u64> {
    log.split_inclusive(|&b| b == b'\n').find_map(seq_of_line)
}

fn last_record_of(log: &mut File) -> io::Result<Option<LastRecord>> {
    let end = log.metadata()?.len();
    let mut look_back = FIRST_LOOK_BACK;
    loop {
        let start = end.saturating_sub(look_back);
        let bytes = read_range(log, start, end - start)?;
        let mut line_end = log.stream_position()?;
        let mut lines = bytes.split_inclusive(|&b| b == b'\n');
        if start > 0 {
            lines.next();
        }
        for line in lines.rev() {
            let len = line.len() as u64;
            line_end -= len;
            if let Some(seq) = seq_of_line(line) {
                return Ok(Some(LastRecord {
                    seq,
                    start: line_end,
                    len,
                    crc: crate::crc32c::crc32c(line),
                }));
            }
        }
        if start == 0 {
            return Ok(None);
        }
        look_back = look_back.saturating_mul(2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ship::tests::lag_of_sake;

    #[test]
    fn the_newest_seq_is_found_behind_torn_corrupt_and_long_lines() {
        let path = std::env::temp_dir().join(format!("taguru-lag-tail-{}", std::process::id()));
        let long = format!("{{\"seq\":7,\"text\":\"{}\"}}\n", "x".repeat(300_000));
        let complete = format!("{{\"seq\":6}}\n{long}");
        let corrupt = "corrupt\n".repeat(20_000);
        let cut_inside = "{\"seq\":9}\n";
        let after_the_cut = "\n".repeat(FIRST_LOOK_BACK as usize - cut_inside.len());
        for (log, newest) in [
            (complete.clone(), Some(7)),
            (format!("{complete}{{\"seq\":8"), Some(7)),
            (format!("{complete}{{\"seq\":8}}"), Some(7)),
            (format!("{complete}{corrupt}"), Some(7)),
            (
                format!("{complete}corrupt{cut_inside}{after_the_cut}"),
                Some(7),
            ),
            (corrupt, None),
            (String::new(), None),
        ] {
            std::fs::write(&path, log).unwrap();
            let mut file = File::open(&path).unwrap();
            let found = last_record_of(&mut file).unwrap();
            assert_eq!(found.map(|it| it.seq), newest);
            assert!(found.is_none_or(|it| it.is_still_in(&mut file).unwrap()));
        }
        std::fs::write(&path, &complete).unwrap();
        let last = last_record_of(&mut File::open(&path).unwrap()).unwrap();
        for (log, is_still_there) in [
            (format!("{complete}{{\"seq\":8}}\n"), true),
            (complete.replace('x', "y"), false),
            ("{\"seq\":6}\n".to_string(), false),
        ] {
            std::fs::write(&path, log).unwrap();
            let mut file = File::open(&path).unwrap();
            assert_eq!(
                last.unwrap().is_still_in(&mut file).unwrap(),
                is_still_there
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    fn meter_beside_a_shipped_log(tag: &str) -> (LagMeter, String, Manifest) {
        let dir = std::env::temp_dir().join(format!("taguru-lag-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", Default::default()).unwrap();
        let passage = crate::passages::PassageSubmission::plain("text");
        let passages = BTreeMap::from([("source".to_string(), passage)]);
        state.store_passages(&id, passages).unwrap().unwrap();
        let name = format!("{id}.passages.wal.jsonl");
        let log = std::fs::read(dir.join(&name)).unwrap();
        let lane = ManifestLane {
            series: 0,
            segments: 1,
            len: log.len() as u64,
            crc: crate::crc32c::crc32c(&log),
            seq: 1,
            incarnation: state.incarnation_of(&id),
        };
        let manifest = Manifest {
            lanes: BTreeMap::from([(name.clone(), lane)]),
            ..Manifest::default()
        };
        (LagMeter::new(dir, state, None), name, manifest)
    }

    #[test]
    fn an_upload_that_was_rolled_back_here_does_not_unship_the_records_before_it() {
        let (mut meter, name, manifest) = meter_beside_a_shipped_log("rolled-back");
        meter.follow(vec![Progress::Landed(manifest.clone())]);
        meter.refresh();
        assert_eq!(
            lag_of_sake(&meter.state, lane_stem(&name), "passages")[0],
            0
        );
        let mut with_the_refused = manifest;
        let lane = with_the_refused.lanes.get_mut(&name).unwrap();
        (lane.len, lane.crc, lane.seq) = (lane.len * 2, !lane.crc, 2);

        meter.follow(vec![Progress::Landed(with_the_refused)]);
        let mut log = std::fs::read(meter.data_dir.join(&name)).unwrap();
        log.push(b'\n');
        std::fs::write(meter.data_dir.join(&name), log).unwrap();
        meter.refresh();

        assert_eq!(
            lag_of_sake(&meter.state, lane_stem(&name), "passages")[0],
            0
        );
        let _ = std::fs::remove_dir_all(&meter.data_dir);
    }

    #[test]
    fn a_log_emptied_before_it_was_first_measured_holds_what_the_manifest_names() {
        let (mut meter, name, manifest) = meter_beside_a_shipped_log("emptied-first");
        crate::wal::reset(&meter.data_dir.join(&name)).unwrap();
        meter.follow(vec![Progress::Landed(manifest)]);

        meter.refresh();

        assert_eq!(
            lag_of_sake(&meter.state, lane_stem(&name), "passages")[0],
            0
        );
        let _ = std::fs::remove_dir_all(&meter.data_dir);
    }

    #[test]
    fn a_new_log_emptied_before_it_was_first_measured_holds_nothing_while_no_manifest_is_read() {
        let (mut meter, name, _) = meter_beside_a_shipped_log("emptied-unread");
        crate::wal::reset(&meter.data_dir.join(&name)).unwrap();
        meter.follow(vec![Progress::BucketUnreadable]);

        meter.refresh();

        assert_eq!(
            lag_of_sake(&meter.state, lane_stem(&name), "passages")[0],
            1
        );
        let _ = std::fs::remove_dir_all(&meter.data_dir);
    }

    #[test]
    fn a_lane_read_from_the_bucket_is_of_a_context_created_here_only_when_this_writer_sent_it() {
        for (manifests_sent, behind) in [(0, 1), (1, 0), (2, 0)] {
            let (mut meter, name, manifest) = meter_beside_a_shipped_log("read-back");
            let mut later = manifest.clone();
            let lane = later.lanes.get_mut(&name).unwrap();
            (lane.len, lane.crc, lane.seq) = (lane.len * 2, !lane.crc, 2);
            let of_a_newer_writer = Manifest {
                generation: manifest.generation + 1,
                ..manifest.clone()
            };
            let as_stored = serde_json::to_vec(&of_a_newer_writer).unwrap();
            let read = Progress::ReadFromBucket(serde_json::from_slice(&as_stored).unwrap());
            let sent = [manifest, later].into_iter().map(Progress::Sent);
            meter.follow(sent.take(manifests_sent).chain([read]).collect());

            meter.refresh();

            assert_eq!(
                lag_of_sake(&meter.state, lane_stem(&name), "passages")[0],
                behind
            );
            let _ = std::fs::remove_dir_all(&meter.data_dir);
        }
    }

    fn manifest_with_passage_snapshot(name: &str, incarnation: Incarnation, seq: u64) -> Manifest {
        let snapshot = ManifestFile {
            snapshot_seq: Some(seq),
            incarnation,
            ..ManifestFile::default()
        };
        Manifest {
            files: BTreeMap::from([(parent_snapshot_of(name).unwrap(), snapshot)]),
            ..Manifest::default()
        }
    }

    fn store_second_passage(meter: &LagMeter, name: &str) {
        let passage = crate::passages::PassageSubmission::plain("text");
        let passages = BTreeMap::from([("second".to_string(), passage)]);
        let stored = meter.state.store_passages(lane_stem(name), passages);
        stored.unwrap().unwrap();
    }

    #[test]
    fn an_older_snapshot_carried_over_does_not_ship_the_records_of_a_context_created_again() {
        for (is_measured_before_the_log_is_emptied, seq_carried_over) in
            [(true, 2), (false, 2), (false, 5)]
        {
            let (mut meter, name, _) = meter_beside_a_shipped_log("carried-over");
            store_second_passage(&meter, &name);
            let carried_over =
                manifest_with_passage_snapshot(&name, Incarnation::default(), seq_carried_over);
            let as_stored = serde_json::to_vec(&carried_over).unwrap();
            let former = serde_json::from_slice(&as_stored).unwrap();
            meter.follow(vec![Progress::ReadFromBucket(former)]);
            if is_measured_before_the_log_is_emptied {
                meter.refresh();
            }
            crate::wal::reset(&meter.data_dir.join(&name)).unwrap();
            meter.refresh();

            meter.follow(vec![Progress::Landed(carried_over)]);
            meter.refresh();

            assert_eq!(
                lag_of_sake(&meter.state, lane_stem(&name), "passages")[0],
                2
            );
            let _ = std::fs::remove_dir_all(&meter.data_dir);
        }
    }

    #[test]
    fn a_carried_snapshot_newer_than_all_a_restarted_context_holds_ships_none_of_it() {
        let (meter, name, _) = meter_beside_a_shipped_log("carried-over-restart");
        store_second_passage(&meter, &name);
        let dir = meter.data_dir.clone();
        drop(meter);
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let mut meter = LagMeter::new(dir, state, None);
        store_second_passage(&meter, &name);
        crate::wal::reset(&meter.data_dir.join(&name)).unwrap();

        let carried_over = manifest_with_passage_snapshot(&name, Incarnation::default(), 5);
        meter.follow(vec![Progress::Landed(carried_over)]);
        meter.refresh();

        assert_eq!(
            lag_of_sake(&meter.state, lane_stem(&name), "passages")[0],
            3
        );
        let _ = std::fs::remove_dir_all(&meter.data_dir);
    }

    #[test]
    fn a_snapshot_that_lands_ships_a_log_that_was_first_seen_during_its_cycle() {
        let (mut meter, name, _) = meter_beside_a_shipped_log("seen-in-cycle");
        store_second_passage(&meter, &name);
        let log = meter.data_dir.join(&name);
        let hidden = log.with_extension("hidden");
        crate::wal::reset(&log).unwrap();
        std::fs::rename(&log, &hidden).unwrap();
        let incarnation = meter.state.incarnation_of(lane_stem(&name));
        let older = manifest_with_passage_snapshot(&name, incarnation, 0);
        meter.follow(vec![Progress::Landed(older)]);
        meter.start_cycle();
        std::fs::rename(&hidden, &log).unwrap();
        meter.refresh();
        let lag = |meter: &LagMeter| lag_of_sake(&meter.state, lane_stem(&name), "passages")[0];
        assert_eq!(lag(&meter), 2);

        let newer = manifest_with_passage_snapshot(&name, incarnation, 2);
        let published = Progress::Published {
            name: name.clone(),
            seq: 0,
        };
        meter.follow(vec![Progress::Landed(newer), published]);
        meter.finish_cycle();

        assert_eq!(lag(&meter), 0);
        let _ = std::fs::remove_dir_all(&meter.data_dir);
    }
}
