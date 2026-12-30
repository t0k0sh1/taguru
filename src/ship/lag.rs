use super::shipper::seq_of_line;
use super::*;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};

const FIRST_LOOK_BACK: u64 = 64 * 1024;

pub(super) struct LaneLag {
    sig: FileSig,
    in_the_bucket: Option<ManifestLane>,
    shipped_seq: Option<u64>,
    newest_in_log: Option<u64>,
    newest_seq: Option<u64>,
    pub(super) pending_since: Option<Instant>,
}

impl LaneLag {
    pub(super) fn measure(
        path: &FsPath,
        in_the_bucket: Option<ManifestLane>,
        earlier: Option<&Self>,
        newest_acknowledged: impl FnOnce(Option<u64>) -> Option<u64>,
    ) -> io::Result<Self> {
        let sig = FileSig::of(&std::fs::metadata(path)?);
        let earlier = earlier.filter(|it| it.sig.is_same_file(sig));
        let same_bucket = earlier.filter(|it| it.in_the_bucket == in_the_bucket);
        let (shipped_seq, newest_in_log) = match same_bucket.filter(|it| it.sig == sig) {
            Some(unchanged) => (unchanged.shipped_seq, unchanged.newest_in_log),
            None => {
                let mut log = File::open(path)?;
                let newest = newest_record_before(&mut log, u64::MAX)?;
                let shipped_seq = shipped_seq(in_the_bucket, &mut log)?;
                (shipped_seq, newest.map(|record| record.seq))
            }
        };
        let newest_seq =
            newest_acknowledged(newest_in_log).or(earlier.and_then(|it| it.newest_seq));
        let shipped_before = same_bucket.and_then(|it| it.shipped_seq);
        let shipped_seq = shipped_seq
            .into_iter()
            .chain(shipped_before)
            .min()
            .or(newest_seq);
        let still_pending = earlier.filter(|it| it.newest_seq > shipped_seq);
        let pending_since = still_pending.and_then(|it| it.pending_since);
        Ok(Self {
            sig,
            in_the_bucket,
            shipped_seq,
            newest_in_log,
            newest_seq,
            pending_since: (newest_seq > shipped_seq)
                .then(|| pending_since.unwrap_or_else(Instant::now)),
        })
    }

    pub(super) fn records(&self) -> u64 {
        let newest = self.newest_seq.unwrap_or(0);
        newest.saturating_sub(self.shipped_seq.unwrap_or(0))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecordEnd {
    seq: u64,
    end: u64,
}

fn shipped_seq(in_the_bucket: Option<ManifestLane>, log: &mut File) -> io::Result<Option<u64>> {
    let before_the_log = oldest_seq(log)?.map(|oldest| oldest.saturating_sub(1));
    let Some(lane) = in_the_bucket.filter(|lane| lane.seq > 0) else {
        return Ok(before_the_log);
    };
    let last_shipped = RecordEnd {
        seq: lane.seq,
        end: lane.len,
    };
    let log_continues_the_lane = newest_record_before(log, lane.len)? == Some(last_shipped);
    Ok(Some(match before_the_log {
        Some(before) if !log_continues_the_lane => before.min(lane.seq),
        _ => lane.seq,
    }))
}

fn oldest_seq(log: &mut File) -> io::Result<Option<u64>> {
    log.seek(SeekFrom::Start(0))?;
    let mut log = BufReader::new(log);
    let mut line = Vec::new();
    while log.read_until(b'\n', &mut line)? > 0 && line.ends_with(b"\n") {
        if let Some(seq) = seq_of_line(&line) {
            return Ok(Some(seq));
        }
        line.clear();
    }
    Ok(None)
}

fn newest_record_before(log: &mut File, end: u64) -> io::Result<Option<RecordEnd>> {
    let end = end.min(log.metadata()?.len());
    let mut look_back = FIRST_LOOK_BACK;
    loop {
        let start = end.saturating_sub(look_back);
        log.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        log.by_ref().take(end - start).read_to_end(&mut bytes)?;
        let mut lines = bytes.split_inclusive(|&b| b == b'\n');
        let cut_off = if start > 0 { lines.next() } else { None };
        let mut line_end = start + bytes.len() as u64;
        for line in lines.rev() {
            if let Some(seq) = seq_of_line(line).filter(|_| line.ends_with(b"\n")) {
                return Ok(Some(RecordEnd { seq, end: line_end }));
            }
            line_end -= line.len() as u64;
        }
        if cut_off.is_none() {
            return Ok(None);
        }
        look_back = look_back.saturating_mul(2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn newest_of(tag: &str, bytes: &[u8], end: u64) -> Option<RecordEnd> {
        let path = std::env::temp_dir().join(format!("taguru-lag-{tag}-{}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        let newest = newest_record_before(&mut File::open(&path).unwrap(), end).unwrap();
        std::fs::remove_file(path).unwrap();
        newest
    }

    #[test]
    fn the_newest_record_is_found_behind_torn_corrupt_and_long_lines() {
        let long = format!("{{\"seq\":7,\"text\":\"{}\"}}\n", "x".repeat(300_000));
        let first = b"{\"seq\":6}\n".to_vec();
        let complete = [&first, long.as_bytes()].concat();
        let whole = complete.len() as u64;
        let seventh = Some(RecordEnd { seq: 7, end: whole });
        for tail in ["", "{\"seq\":8", "corrupt\n", "corrupt\n{\"seq\":8}"] {
            let bytes = [&complete, tail.as_bytes()].concat();
            assert_eq!(newest_of("tail", &bytes, u64::MAX), seventh, "{tail:?}");
            assert_eq!(newest_of("tail", &bytes, whole), seventh, "{tail:?}");
        }
        let sixth = Some(RecordEnd { seq: 6, end: 10 });
        assert_eq!(newest_of("cut", &complete, whole - 1), sixth);
        assert_eq!(newest_of("none", b"", u64::MAX), None);
        assert_eq!(newest_of("torn", b"{\"seq\":1}", u64::MAX), None);
    }
}
