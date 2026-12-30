use super::naming::is_passage_log;
use super::*;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

const FIRST_LOOK_BACK: u64 = 64 * 1024;

pub(super) const LAG_REFRESH: Duration = Duration::from_secs(1);

pub(super) struct LagMeter {
    data_dir: PathBuf,
    state: AppState,
    hydration: Option<Arc<crate::hydrate::Hydrator>>,
    landed: Option<Manifest>,
    lanes: BTreeMap<String, LaneLag>,
}

#[derive(Clone)]
pub(super) struct LaneLag {
    created: Option<SystemTime>,
    sig: FileSig,
    last_record: Option<LastRecord>,
    newest_seq: Option<u64>,
    shipped_seq: Option<u64>,
    pending_since: Option<Instant>,
}

impl LaneLag {
    fn is_of_same_file(&self, created: Option<SystemTime>, sig: FileSig) -> bool {
        self.created == created && self.sig.is_same_file(sig)
    }
}

impl LagMeter {
    pub(super) fn new(
        data_dir: PathBuf,
        state: AppState,
        hydration: Option<Arc<crate::hydrate::Hydrator>>,
    ) -> Self {
        Self {
            data_dir,
            state,
            hydration,
            landed: None,
            lanes: BTreeMap::new(),
        }
    }

    pub(super) fn note_landed(&mut self, manifest: Manifest) {
        self.landed = Some(manifest);
    }

    pub(super) fn refresh(&mut self) {
        let mut names: BTreeSet<String> = self.lanes.keys().cloned().collect();
        names.extend(self.logs_on_disk().unwrap_or_default());
        for name in names {
            match self.measure(&name) {
                Ok(lane) => {
                    self.lanes.insert(name.clone(), lane);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    self.lanes.remove(&name);
                    let (_, lane_kind) = lane_metric_labels(&self.state, &name);
                    let metrics = self.state.metrics();
                    metrics.forget_replication_lane(lane_stem(&name), lane_kind);
                }
                Err(_) => {}
            }
            if let Some(lane) = self.lanes.get(&name) {
                self.report(&name, lane);
            }
        }
    }

    pub(super) fn lanes(&self) -> BTreeMap<String, LaneLag> {
        self.lanes.clone()
    }

    /// Everything acknowledged before a cycle read the first file is in
    /// the bucket after it: in the segments of the log, or in the
    /// snapshot that emptied the log.
    pub(super) fn settle(&mut self, cycle: SettledLanes, before: &BTreeMap<String, LaneLag>) {
        if self.landed.is_some() && !cycle.published {
            return;
        }
        for (name, uploaded_seq) in cycle.uploaded {
            let Some(lane) = self.lanes.get_mut(&name) else {
                continue;
            };
            let before = before.get(&name);
            if let Some(before) = before.filter(|it| it.is_of_same_file(lane.created, lane.sig)) {
                let uploaded_seq = Some(uploaded_seq).filter(|&seq| seq > 0);
                lane.shipped_seq = before.newest_seq.max(uploaded_seq);
            }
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
        let (context, lane_kind) = lane_metric_labels(&self.state, name);
        self.state.metrics().note_replication_lane(
            lane_stem(name),
            &context,
            lane_kind,
            behind,
            age_secs,
        );
    }

    fn measure(&self, name: &str) -> io::Result<LaneLag> {
        let path = self.data_dir.join(name);
        let metadata = std::fs::metadata(&path)?;
        let created = metadata.created().ok();
        let sig = FileSig::of(&metadata);
        let known = self.lanes.get(name);
        let earlier = known.filter(|it| it.is_of_same_file(created, sig));
        let unchanged = earlier.filter(|it| it.sig == sig);
        let mut log = File::open(&path)?;
        let last_record = match unchanged {
            Some(unchanged) => unchanged.last_record,
            None => last_record_of(&mut log)?,
        };
        let newest_seq = self
            .state
            .newest_acknowledged_seq(
                lane_stem(name),
                is_passage_log(name),
                last_record.map(|it| it.seq),
            )
            .or(earlier.and_then(|it| it.newest_seq));
        let has_only_grown = unchanged.is_some()
            || match earlier.and_then(|it| it.last_record) {
                Some(former) => former.is_still_in(&mut log)?,
                None => false,
            };
        let replaced_by_an_empty_log =
            known.is_some() && earlier.is_none() && last_record.is_none();
        let known_shipped = earlier.and_then(|it| it.shipped_seq);
        let shipped_seq = match known_shipped.or(replaced_by_an_empty_log.then_some(0)) {
            Some(shipped_seq) if has_only_grown => Some(shipped_seq),
            known => self
                .shipped_seq_of_records(name, &std::fs::read(&path)?, known)
                .or(newest_seq),
        };
        let still_pending = earlier.filter(|it| it.newest_seq > shipped_seq);
        let pending_since = still_pending.and_then(|it| it.pending_since);
        Ok(LaneLag {
            created,
            sig,
            last_record,
            newest_seq,
            shipped_seq,
            pending_since: (newest_seq > shipped_seq)
                .then(|| pending_since.unwrap_or_else(Instant::now)),
        })
    }

    fn shipped_seq_of_records(&self, name: &str, log: &[u8], known: Option<u64>) -> Option<u64> {
        let before_the_log = oldest_seq(log).map(|oldest| oldest.saturating_sub(1));
        if known.is_some_and(|known| before_the_log.is_none_or(|before| before >= known)) {
            return known;
        }
        let lane = match &self.landed {
            Some(landed) => landed.lanes.get(name).copied(),
            None => self.hydration.as_ref().and_then(|it| it.shipped_lane(name)),
        };
        let shipped_seq = match lane.filter(|lane| lane.seq > 0) {
            Some(lane) if lane.is_prefix_of(log) => Some(lane.seq),
            Some(lane) => Some(before_the_log.map_or(lane.seq, |seq| seq.min(lane.seq))),
            None => before_the_log.or_else(|| self.lacks_the_snapshot_of(name).then_some(0)),
        };
        shipped_seq.into_iter().chain(known).min()
    }

    fn lacks_the_snapshot_of(&self, name: &str) -> bool {
        let snapshot = parent_snapshot_of(name).expect("lane names always carry a wal suffix");
        let landed = self.landed.as_ref();
        landed.is_some_and(|it| !it.files.contains_key(&snapshot))
    }
}

#[derive(Default)]
pub(super) struct SettledLanes {
    pub(super) uploaded: BTreeMap<String, u64>,
    pub(super) published: bool,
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
        let mut line_end = start + bytes.len() as u64;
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

    #[test]
    fn the_newest_seq_is_found_behind_torn_corrupt_and_long_lines() {
        let path = std::env::temp_dir().join(format!("taguru-lag-tail-{}", std::process::id()));
        let long = format!("{{\"seq\":7,\"text\":\"{}\"}}\n", "x".repeat(300_000));
        let complete = format!("{{\"seq\":6}}\n{long}");
        let corrupt = "corrupt\n".repeat(20_000);
        for (log, newest) in [
            (complete.clone(), Some(7)),
            (format!("{complete}{{\"seq\":8"), Some(7)),
            (format!("{complete}{{\"seq\":8}}"), Some(7)),
            (format!("{complete}{corrupt}"), Some(7)),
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
}
