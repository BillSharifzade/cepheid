//! A write-ahead log of checksummed records, split into segments.
//!
//! Layout of a segment: an 8-byte magic, then records of
//! `u32 length | u32 crc32(payload) | payload`. The payload starts with a type byte.
//! Every segment defines the series it uses before first use, so a segment can be replayed
//! on its own. A torn or corrupt tail of the final segment is cut off on recovery; a
//! damaged earlier segment is reported as an error because dropping it would hide data loss.

#![deny(clippy::indexing_slicing)]

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::bytes::{ByteReader, put_str16};
use crate::error::{Error, Result};
use crate::model::Labels;

const MAGIC: &[u8; 8] = b"CPHDWAL1";
/// Largest payload a reader accepts.
pub const MAX_RECORD: usize = 16 << 20;
/// Samples per record when a batch is split.
const SAMPLES_PER_RECORD: usize = 32_768;
const T_SERIES: u8 = 1;
const T_SAMPLES: u8 = 2;

/// When appended data is forced to disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// `fdatasync` after every append: a batch that was acknowledged survives power loss.
    Always,
    /// Leave flushing to the operating system. A killed process loses nothing; a power cut may.
    Never,
}

/// One logical entry of the log.
#[derive(Debug, Clone, PartialEq)]
pub enum Record {
    /// Declares that `id` stands for this label set within the segment.
    Series {
        /// Segment-local reference.
        id: u32,
        /// Label pairs.
        labels: Vec<(String, String)>,
    },
    /// Samples as `(series id, timestamp, value bits)`.
    Samples(Vec<(u32, i64, u64)>),
}

fn segment_path(dir: &Path, seq: u64) -> PathBuf {
    dir.join(format!("{seq:08}.wal"))
}

/// Sequence numbers of the segments in `dir`, ascending.
pub fn list_segments(dir: &Path) -> Result<Vec<u64>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        if let Some(stem) = name.strip_suffix(".wal") {
            if let Ok(n) = stem.parse::<u64>() {
                out.push(n);
            }
        }
    }
    out.sort_unstable();
    Ok(out)
}

/// Fsyncs a directory so that renames and creations in it are durable.
pub fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// The writing end of the log.
#[derive(Debug)]
pub struct Wal {
    dir: PathBuf,
    file: File,
    seq: u64,
    size: u64,
    sync: SyncMode,
    segment_max: u64,
    logged: HashSet<u32>,
    scratch: Vec<u8>,
}

impl Wal {
    /// Starts a new segment numbered `seq`.
    pub fn create(dir: &Path, seq: u64, sync: SyncMode, segment_max: u64) -> Result<Self> {
        let file = open_segment(dir, seq)?;
        Ok(Self {
            dir: dir.to_owned(),
            file,
            seq,
            size: MAGIC.len() as u64,
            sync,
            segment_max,
            logged: HashSet::new(),
            scratch: Vec::new(),
        })
    }

    /// Number of the segment being written.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Appends samples, first declaring any series the current segment has not seen.
    /// `labels_of` must know every id used in `samples`.
    pub fn append(
        &mut self,
        samples: &[(u32, i64, u64)],
        labels_of: &dyn Fn(u32) -> Option<Labels>,
    ) -> Result<()> {
        self.scratch.clear();
        let mut declared: Vec<u32> = Vec::new();
        let mut buf = std::mem::take(&mut self.scratch);
        for (id, _, _) in samples {
            if self.logged.contains(id) || declared.contains(id) {
                continue;
            }
            let labels =
                labels_of(*id).ok_or_else(|| Error::invalid("sample for an unknown series"))?;
            frame(&mut buf, |p| {
                p.push(T_SERIES);
                p.extend_from_slice(&id.to_le_bytes());
                p.extend_from_slice(&(labels.len() as u16).to_le_bytes());
                for (k, v) in labels.iter() {
                    put_str16(p, k);
                    put_str16(p, v);
                }
            });
            declared.push(*id);
        }
        for part in samples.chunks(SAMPLES_PER_RECORD) {
            frame(&mut buf, |p| {
                p.push(T_SAMPLES);
                p.extend_from_slice(&(part.len() as u32).to_le_bytes());
                for (id, t, v) in part {
                    p.extend_from_slice(&id.to_le_bytes());
                    p.extend_from_slice(&t.to_le_bytes());
                    p.extend_from_slice(&v.to_le_bytes());
                }
            });
        }
        let result = self.write_out(&buf);
        buf.clear();
        self.scratch = buf;
        result?;
        self.logged.extend(declared);
        if self.size >= self.segment_max {
            self.rotate()?;
        }
        Ok(())
    }

    fn write_out(&mut self, buf: &[u8]) -> Result<()> {
        if let Err(e) = self.file.write_all(buf) {
            // Remove a partial record so that later appends stay readable.
            let _ = self.file.set_len(self.size);
            return Err(e.into());
        }
        if self.sync == SyncMode::Always {
            self.file.sync_data()?;
        }
        self.size += buf.len() as u64;
        Ok(())
    }

    /// Closes the current segment and opens the next one. Returns the new sequence number.
    pub fn rotate(&mut self) -> Result<u64> {
        if self.sync == SyncMode::Always {
            self.file.sync_data()?;
        }
        let next = self.seq + 1;
        self.file = open_segment(&self.dir, next)?;
        self.seq = next;
        self.size = MAGIC.len() as u64;
        self.logged.clear();
        Ok(next)
    }

    /// Deletes every segment older than `seq`.
    pub fn delete_before(dir: &Path, seq: u64) -> Result<()> {
        for s in list_segments(dir)? {
            if s < seq {
                fs::remove_file(segment_path(dir, s))?;
            }
        }
        Ok(())
    }
}

fn open_segment(dir: &Path, seq: u64) -> Result<File> {
    let path = segment_path(dir, seq);
    let mut file = OpenOptions::new()
        .create_new(true)
        .append(true)
        .open(&path)?;
    file.write_all(MAGIC)?;
    file.sync_all()?;
    sync_dir(dir)?;
    Ok(file)
}

fn frame(out: &mut Vec<u8>, fill: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0u8; 8]);
    fill(out);
    let payload = out.get(start + 8..).unwrap_or_default();
    let len = (payload.len() as u32).to_le_bytes();
    let crc = crc32fast::hash(payload).to_le_bytes();
    if let Some(head) = out.get_mut(start..start + 8) {
        head.iter_mut()
            .zip(len.iter().chain(crc.iter()))
            .for_each(|(d, s)| *d = *s);
    }
}

fn decode_payload(payload: &[u8]) -> Result<Record> {
    let mut r = ByteReader::new(payload);
    match r.u8()? {
        T_SERIES => {
            let id = r.u32()?;
            let n = usize::from(r.u16()?);
            let mut labels = Vec::with_capacity(n.min(r.remaining() / 4));
            for _ in 0..n {
                let k = r.str16()?.to_owned();
                let v = r.str16()?.to_owned();
                labels.push((k, v));
            }
            Ok(Record::Series { id, labels })
        }
        T_SAMPLES => {
            let n = r.u32()? as usize;
            if n > r.remaining() / 20 {
                return Err(Error::corrupt("sample count exceeds record size"));
            }
            let mut out = Vec::with_capacity(n);
            for _ in 0..n {
                out.push((r.u32()?, r.i64()?, r.u64()?));
            }
            Ok(Record::Samples(out))
        }
        t => Err(Error::corrupt(format!("unknown record type {t}"))),
    }
}

/// What recovery found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReplayReport {
    /// Records handed to the callback.
    pub records: u64,
    /// Highest segment number seen, if any.
    pub last_segment: Option<u64>,
    /// Bytes cut from the end of the final segment because they were torn or corrupt.
    pub truncated_bytes: u64,
}

/// Reads every segment in `dir` in order and passes each record to `f` together with its
/// segment number. Cuts a damaged tail off the final segment.
pub fn replay(dir: &Path, mut f: impl FnMut(u64, Record) -> Result<()>) -> Result<ReplayReport> {
    let segments = list_segments(dir)?;
    let mut report = ReplayReport::default();
    for (i, seq) in segments.iter().enumerate() {
        let is_last = i + 1 == segments.len();
        let path = segment_path(dir, *seq);
        let data = fs::read(&path)?;
        if data.len() < MAGIC.len() && is_last {
            fs::remove_file(&path)?;
            continue;
        }
        if data.get(..MAGIC.len()) != Some(&MAGIC[..]) {
            return Err(Error::corrupt(format!(
                "{} has a bad header",
                path.display()
            )));
        }
        report.last_segment = Some(*seq);
        let mut pos = MAGIC.len();
        loop {
            match read_record(&data, pos) {
                Ok(Some((rec, next))) => {
                    f(*seq, rec)?;
                    report.records += 1;
                    pos = next;
                }
                Ok(None) => break,
                Err(e) if !is_last => {
                    return Err(Error::corrupt(format!(
                        "{} at byte {pos}: {e}",
                        path.display()
                    )));
                }
                Err(_) => {
                    report.truncated_bytes = (data.len() - pos) as u64;
                    let file = OpenOptions::new().write(true).open(&path)?;
                    file.set_len(pos as u64)?;
                    file.sync_all()?;
                    break;
                }
            }
        }
    }
    Ok(report)
}

/// `Ok(None)` at a clean end of data.
fn read_record(data: &[u8], pos: usize) -> Result<Option<(Record, usize)>> {
    if pos == data.len() {
        return Ok(None);
    }
    let mut r = ByteReader::new(data.get(pos..).unwrap_or_default());
    let len = r.u32()? as usize;
    let crc = r.u32()?;
    if len > MAX_RECORD {
        return Err(Error::corrupt("record is implausibly long"));
    }
    let payload = r.take(len)?;
    if crc32fast::hash(payload) != crc {
        return Err(Error::corrupt("checksum mismatch"));
    }
    Ok(Some((decode_payload(payload)?, pos + 8 + len)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn labels(i: u32) -> Labels {
        Labels::from_pairs([("__name__", "m".to_owned()), ("i", i.to_string())])
    }

    fn collect(dir: &Path) -> Result<(Vec<Record>, ReplayReport)> {
        let mut recs = Vec::new();
        let rep = replay(dir, |_, r| {
            recs.push(r);
            Ok(())
        })?;
        Ok((recs, rep))
    }

    fn write_batches(dir: &Path, batches: &[Vec<(u32, i64, u64)>]) {
        let mut w = Wal::create(dir, 1, SyncMode::Never, u64::MAX).unwrap();
        for b in batches {
            w.append(b, &|id| Some(labels(id))).unwrap();
        }
    }

    #[test]
    fn records_come_back_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let batches = vec![vec![(1, 10, 1), (2, 10, 2)], vec![(1, 20, 3)]];
        write_batches(dir.path(), &batches);
        let (recs, rep) = collect(dir.path()).unwrap();
        assert_eq!(rep.records, 4);
        assert_eq!(recs.len(), 4);
        assert!(matches!(&recs[0], Record::Series { id: 1, .. }));
        assert_eq!(recs[2], Record::Samples(batches[0].clone()));
        assert_eq!(recs[3], Record::Samples(batches[1].clone()));
    }

    #[test]
    fn rotation_redeclares_series() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = Wal::create(dir.path(), 1, SyncMode::Never, u64::MAX).unwrap();
        w.append(&[(7, 1, 1)], &|id| Some(labels(id))).unwrap();
        assert_eq!(w.rotate().unwrap(), 2);
        w.append(&[(7, 2, 2)], &|id| Some(labels(id))).unwrap();
        let mut segs = Vec::new();
        replay(dir.path(), |s, r| {
            if matches!(r, Record::Series { .. }) {
                segs.push(s);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(segs, [1, 2]);
        Wal::delete_before(dir.path(), 2).unwrap();
        assert_eq!(list_segments(dir.path()).unwrap(), [2]);
    }

    proptest! {
        #[test]
        fn any_truncation_recovers_a_prefix(
            batches in proptest::collection::vec(
                proptest::collection::vec((0u32..5, any::<i64>(), any::<u64>()), 1..20), 1..8),
            cut in any::<usize>(),
        ) {
            let dir = tempfile::tempdir().unwrap();
            write_batches(dir.path(), &batches);
            let (full, _) = collect(dir.path()).unwrap();
            let path = segment_path(dir.path(), 1);
            let len = fs::metadata(&path).unwrap().len() as usize;
            let cut = cut % (len + 1);
            OpenOptions::new().write(true).open(&path).unwrap().set_len(cut as u64).unwrap();
            let (got, rep) = collect(dir.path()).unwrap();
            prop_assert!(got.len() <= full.len());
            prop_assert_eq!(&got[..], &full[..got.len()]);
            // Recovery leaves a file that replays cleanly and identically.
            let (again, rep2) = collect(dir.path()).unwrap();
            prop_assert_eq!(&again, &got);
            prop_assert_eq!(rep2.truncated_bytes, 0);
            let _ = rep;
        }

        #[test]
        fn a_flipped_bit_never_yields_wrong_data(
            batches in proptest::collection::vec(
                proptest::collection::vec((0u32..5, any::<i64>(), any::<u64>()), 1..20), 1..6),
            at in any::<usize>(),
            bit in 0u8..8,
        ) {
            let dir = tempfile::tempdir().unwrap();
            write_batches(dir.path(), &batches);
            let (full, _) = collect(dir.path()).unwrap();
            let path = segment_path(dir.path(), 1);
            let mut data = fs::read(&path).unwrap();
            let i = MAGIC.len() + at % (data.len() - MAGIC.len());
            data[i] ^= 1 << bit;
            fs::write(&path, &data).unwrap();
            let (got, _) = collect(dir.path()).unwrap();
            prop_assert!(got.len() < full.len() || got == full);
            prop_assert_eq!(&got[..], &full[..got.len()]);
        }
    }

    #[test]
    fn damage_in_an_older_segment_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = Wal::create(dir.path(), 1, SyncMode::Never, u64::MAX).unwrap();
        w.append(&[(1, 1, 1)], &|id| Some(labels(id))).unwrap();
        w.rotate().unwrap();
        w.append(&[(1, 2, 2)], &|id| Some(labels(id))).unwrap();
        let path = segment_path(dir.path(), 1);
        let mut data = fs::read(&path).unwrap();
        let n = data.len();
        data[n - 1] ^= 0xff;
        fs::write(&path, data).unwrap();
        assert!(matches!(collect(dir.path()), Err(Error::Corrupt(_))));
    }

    #[test]
    fn garbage_is_rejected_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(segment_path(dir.path(), 1), b"definitely not a wal segment").unwrap();
        assert!(collect(dir.path()).is_err());
        fs::write(segment_path(dir.path(), 1), b"CPH").unwrap();
        assert!(collect(dir.path()).unwrap().0.is_empty());
    }
}
