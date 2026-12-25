//! The database: a head of recent samples backed by a write-ahead log, plus immutable
//! blocks on disk.
//!
//! Ingest appends to the log, then to per-series Gorilla encoders in memory. When the head
//! spans a block's worth of time it is written out as a block and the log segments it
//! covers are deleted. Blocks older than the retention period are deleted too.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::Duration;

use crate::block::{self, Block, ChunkSrc, RawChunk};
use crate::codec::Encoder;
use crate::error::{Error, Result};
use crate::index::{Index, Matcher, SeriesId};
use crate::model::{Labels, Limits, Sample, Ts};
use crate::wal::{self, Record, SyncMode, Wal};

/// Samples per chunk before a new one is started.
pub const CHUNK_SAMPLES: u32 = 120;

/// Bounds on one query.
#[derive(Debug, Clone)]
pub struct QueryLimits {
    /// Most series one selector may match.
    pub max_series: usize,
    /// Most samples one query may decode or visit.
    pub max_samples: usize,
    /// Most evaluation steps in a range query.
    pub max_steps: usize,
    /// Wall-clock budget.
    pub timeout: Duration,
    /// How far back an instant selector looks for a sample, in milliseconds.
    pub lookback_ms: i64,
}

impl Default for QueryLimits {
    fn default() -> Self {
        Self {
            max_series: 20_000,
            max_samples: 5_000_000,
            max_steps: 11_000,
            timeout: Duration::from_secs(20),
            lookback_ms: 300_000,
        }
    }
}

/// Settings for [`Db::open`].
#[derive(Debug, Clone)]
pub struct Options {
    /// Input bounds.
    pub limits: Limits,
    /// Query bounds.
    pub query: QueryLimits,
    /// Log durability.
    pub sync: SyncMode,
    /// Blocks whose newest sample is older than this, measured from the newest sample in the
    /// database, are deleted. Milliseconds.
    pub retention_ms: i64,
    /// The head is written out as a block once it spans this much time. Milliseconds.
    pub block_span_ms: i64,
    /// Or once it holds this many samples.
    pub max_head_samples: u64,
    /// Size at which a log segment is closed.
    pub wal_segment_bytes: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            query: QueryLimits::default(),
            sync: SyncMode::Always,
            retention_ms: 15 * 24 * 3_600_000,
            block_span_ms: 2 * 3_600_000,
            max_head_samples: 20_000_000,
            wal_segment_bytes: 32 << 20,
        }
    }
}

/// One sample with its series.
#[derive(Debug, Clone)]
pub struct Row {
    /// Series identity.
    pub labels: Labels,
    /// Time.
    pub t: Ts,
    /// Value.
    pub v: f64,
}

/// What happened to the samples of one append.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AppendReport {
    /// Stored.
    pub accepted: u64,
    /// Same timestamp as the previous sample of the series; ignored.
    pub duplicate: u64,
    /// Older than the previous sample of the series; dropped.
    pub out_of_order: u64,
    /// Would have created a series beyond the limit; dropped.
    pub series_limit: u64,
    /// Labels or series reference rejected; dropped.
    pub invalid: u64,
}

impl AppendReport {
    /// Samples that were not stored.
    pub fn rejected(&self) -> u64 {
        self.out_of_order + self.series_limit + self.invalid
    }
}

/// Counters and sizes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stats {
    /// Live series.
    pub series: u64,
    /// Samples in the head.
    pub head_samples: u64,
    /// Bytes of encoded head data.
    pub head_bytes: u64,
    /// Blocks on disk.
    pub blocks: u64,
    /// Bytes of block files.
    pub block_bytes: u64,
    /// Samples in blocks.
    pub block_samples: u64,
    /// Samples accepted since the process started.
    pub ingested: u64,
    /// Oldest timestamp held.
    pub min_t: Option<Ts>,
    /// Newest timestamp held.
    pub max_t: Option<Ts>,
}

/// The chunks of one series that overlap a time range.
#[derive(Debug, Clone)]
pub struct SeriesChunks {
    /// Id.
    pub id: SeriesId,
    /// Labels.
    pub labels: Labels,
    /// Chunks in time order.
    pub chunks: Vec<RawChunk>,
}

impl SeriesChunks {
    /// Decodes the samples with `min_t <= t <= max_t`.
    pub fn samples(&self, min_t: Ts, max_t: Ts) -> Result<Vec<Sample>> {
        let mut out = Vec::new();
        for c in &self.chunks {
            for (t, v) in c.decode()? {
                if t >= min_t && t <= max_t {
                    out.push(Sample { t, v });
                }
            }
        }
        Ok(out)
    }
}

#[derive(Debug)]
struct HeadSeries {
    enc: Encoder,
    first_t: Ts,
    done: Vec<RawChunk>,
}

impl HeadSeries {
    fn new() -> Self {
        Self {
            enc: Encoder::new(),
            first_t: 0,
            done: Vec::new(),
        }
    }

    fn push(&mut self, t: Ts, v: f64) {
        if self.enc.count() == 0 {
            self.first_t = t;
        }
        self.enc.push(t, v);
        if self.enc.count() >= CHUNK_SAMPLES {
            let full = std::mem::take(&mut self.enc);
            self.done.push(RawChunk {
                min_t: self.first_t,
                max_t: t,
                count: full.count(),
                bytes: full.bytes().to_vec(),
            });
        }
    }

    fn open_chunk(&self, last_t: Ts) -> Option<RawChunk> {
        (self.enc.count() > 0).then(|| RawChunk {
            min_t: self.first_t,
            max_t: last_t,
            count: self.enc.count(),
            bytes: self.enc.bytes().to_vec(),
        })
    }
}

/// Recent samples, one encoder per series.
#[derive(Debug, Default)]
struct Head {
    series: Vec<Option<Box<HeadSeries>>>,
    samples: u64,
    min_t: Option<Ts>,
}

impl Head {
    fn push(&mut self, id: SeriesId, t: Ts, v: f64) {
        let i = id as usize;
        if self.series.len() <= i {
            self.series.resize_with(i + 1, || None);
        }
        if let Some(slot) = self.series.get_mut(i) {
            slot.get_or_insert_with(|| Box::new(HeadSeries::new()))
                .push(t, v);
        }
        self.samples += 1;
        self.min_t = Some(self.min_t.map_or(t, |m| m.min(t)));
    }
}

#[derive(Debug)]
struct State {
    index: Index,
    head: Head,
    last_t: Vec<Ts>,
    blocks: Vec<Block>,
    wal: Wal,
    next_block: u64,
    max_t: Option<Ts>,
    ingested: u64,
}

/// The time-series database. Cheap to share by reference between threads.
#[derive(Debug)]
pub struct Db {
    dir: PathBuf,
    opts: Options,
    state: RwLock<State>,
    _lock: DirLock,
}

/// The lock on the database directory, released when this is dropped.
///
/// Closing the file is not enough. If another thread is starting a program at that moment, the
/// child holds a copy of every descriptor until it runs `exec`, and the lock lives as long as any
/// copy does. Unlocking releases it at once.
#[derive(Debug)]
struct DirLock(File);

impl Drop for DirLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn wal_dir(dir: &Path) -> PathBuf {
    dir.join("wal")
}
fn block_dir(dir: &Path) -> PathBuf {
    dir.join("blocks")
}

fn poisoned<T>(_: T) -> Error {
    Error::Io(std::io::Error::other(
        "database lock poisoned by an earlier panic",
    ))
}

impl Db {
    /// Opens or creates a database in `dir`, recovering from the log.
    pub fn open(dir: &Path, opts: Options) -> Result<Self> {
        fs::create_dir_all(wal_dir(dir))?;
        fs::create_dir_all(block_dir(dir))?;
        let lock = File::create(dir.join("LOCK"))?;
        lock.try_lock()
            .map_err(|_| Error::invalid("the database directory is in use"))?;

        let mut index = Index::new();
        let mut last_t: Vec<Ts> = Vec::new();
        let mut blocks = Vec::new();
        let mut names: Vec<(u64, PathBuf)> = Vec::new();
        for entry in fs::read_dir(block_dir(dir))? {
            let path = entry?.path();
            match path.extension().and_then(|e| e.to_str()) {
                Some("tmp") => fs::remove_file(&path)?,
                Some("blk") => {
                    let seq = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .and_then(|s| s.parse().ok());
                    if let Some(seq) = seq {
                        names.push((seq, path));
                    }
                }
                _ => {}
            }
        }
        names.sort();
        for (seq, path) in names {
            let b = Block::open(&path, seq, &mut |labels| index.insert(&labels))?;
            for id in b.series_ids() {
                set_last(&mut last_t, id, b.last_t(id).unwrap_or(Ts::MIN));
            }
            blocks.push(b);
        }
        let wal_floor = blocks.iter().map(|b| b.meta.wal_upto).max().unwrap_or(0);
        Wal::delete_before(&wal_dir(dir), wal_floor)?;
        let next_block = blocks.last().map_or(1, |b| b.seq + 1);
        let mut max_t = blocks.iter().map(|b| b.meta.max_t).max();

        let mut head = Head::default();
        let mut refs: HashMap<u32, Option<SeriesId>> = HashMap::new();
        let mut current = 0u64;
        let report = wal::replay(&wal_dir(dir), |seg, rec| {
            if seg != current {
                current = seg;
                refs.clear();
            }
            match rec {
                Record::Series { id, labels } => {
                    let resolved = Labels::validated(labels, &opts.limits)
                        .ok()
                        .map(|l| index.insert(&l));
                    refs.insert(id, resolved);
                }
                Record::Samples(samples) => {
                    for (r, t, bits) in samples {
                        let Some(Some(id)) = refs.get(&r) else {
                            continue;
                        };
                        let last = last_t.get(*id as usize).copied().unwrap_or(Ts::MIN);
                        if t <= last {
                            continue;
                        }
                        set_last(&mut last_t, *id, t);
                        head.push(*id, t, f64::from_bits(bits));
                        max_t = Some(max_t.map_or(t, |m| m.max(t)));
                    }
                }
            }
            Ok(())
        })?;
        let next_seq = report.last_segment.unwrap_or(0).max(wal_floor) + 1;
        let wal = Wal::create(&wal_dir(dir), next_seq, opts.sync, opts.wal_segment_bytes)?;
        let st = State {
            index,
            head,
            last_t,
            blocks,
            wal,
            next_block,
            max_t,
            ingested: 0,
        };
        let db = Self {
            dir: dir.to_owned(),
            opts,
            state: RwLock::new(st),
            _lock: DirLock(lock),
        };
        db.maybe_flush()?;
        Ok(db)
    }

    /// The options in force.
    pub fn options(&self) -> &Options {
        &self.opts
    }

    /// Appends samples, creating series as needed. Samples that violate a rule are counted in
    /// the report and skipped; an `Err` means the log could not be written.
    pub fn append(&self, rows: &[Row]) -> Result<AppendReport> {
        if rows.len() > self.opts.limits.max_batch {
            return Err(Error::limit(format!("batch of {} samples", rows.len())));
        }
        let mut report = AppendReport::default();
        let mut entries: Vec<(SeriesId, Ts, u64)> = Vec::with_capacity(rows.len());
        let mut st = self.state.write().map_err(poisoned)?;
        let mut prev: Option<(&Labels, SeriesId)> = None;
        for row in rows {
            let id = match prev {
                Some((l, id)) if l == &row.labels => id,
                _ => match self.resolve(&mut st, &row.labels) {
                    Ok(id) => id,
                    Err(Error::Limit(_)) => {
                        report.series_limit += 1;
                        continue;
                    }
                    Err(_) => {
                        report.invalid += 1;
                        continue;
                    }
                },
            };
            prev = Some((&row.labels, id));
            entries.push((id, row.t, row.v.to_bits()));
        }
        self.commit(&mut st, entries, &mut report)?;
        drop(st);
        self.maybe_flush()?;
        Ok(report)
    }

    /// Finds or creates the series for `labels`.
    pub fn series_ref(&self, labels: &Labels) -> Result<SeriesId> {
        let mut st = self.state.write().map_err(poisoned)?;
        self.resolve(&mut st, labels)
    }

    /// Appends samples for series that were obtained from [`Db::series_ref`].
    pub fn append_refs(&self, rows: &[(SeriesId, Ts, f64)]) -> Result<AppendReport> {
        if rows.len() > self.opts.limits.max_batch {
            return Err(Error::limit(format!("batch of {} samples", rows.len())));
        }
        let mut report = AppendReport::default();
        let entries = rows
            .iter()
            .map(|(id, t, v)| (*id, *t, v.to_bits()))
            .collect();
        let mut st = self.state.write().map_err(poisoned)?;
        self.commit(&mut st, entries, &mut report)?;
        drop(st);
        self.maybe_flush()?;
        Ok(report)
    }

    fn resolve(&self, st: &mut State, labels: &Labels) -> Result<SeriesId> {
        if let Some(id) = st.index.get(labels) {
            return Ok(id);
        }
        let checked = Labels::validated(labels.iter(), &self.opts.limits)
            .map_err(|e| Error::invalid(e.to_string()))?;
        if st.index.len() >= self.opts.limits.max_series {
            return Err(Error::limit(format!(
                "more than {} series",
                self.opts.limits.max_series
            )));
        }
        Ok(st.index.insert(&checked))
    }

    fn commit(
        &self,
        st: &mut State,
        entries: Vec<(SeriesId, Ts, u64)>,
        report: &mut AppendReport,
    ) -> Result<()> {
        let mut accepted: Vec<(u32, i64, u64)> = Vec::with_capacity(entries.len());
        let mut undo: Vec<(SeriesId, Ts)> = Vec::new();
        for (id, t, bits) in entries {
            if st.index.labels(id).is_none() {
                report.invalid += 1;
                continue;
            }
            let last = st.last_t.get(id as usize).copied().unwrap_or(Ts::MIN);
            if t == last {
                report.duplicate += 1;
            } else if t < last {
                report.out_of_order += 1;
            } else {
                undo.push((id, last));
                set_last(&mut st.last_t, id, t);
                accepted.push((id, t, bits));
            }
        }
        if accepted.is_empty() {
            return Ok(());
        }
        let State { wal, index, .. } = &mut *st;
        if let Err(e) = wal.append(&accepted, &|id| index.labels(id).cloned()) {
            for (id, old) in undo.into_iter().rev() {
                set_last(&mut st.last_t, id, old);
            }
            return Err(e);
        }
        for (id, t, bits) in &accepted {
            st.head.push(*id, *t, f64::from_bits(*bits));
            st.max_t = Some(st.max_t.map_or(*t, |m| m.max(*t)));
        }
        report.accepted += accepted.len() as u64;
        st.ingested += accepted.len() as u64;
        Ok(())
    }

    fn maybe_flush(&self) -> Result<()> {
        let due = {
            let st = self.state.read().map_err(poisoned)?;
            let span = match (st.head.min_t, st.max_t) {
                (Some(a), Some(b)) => b.saturating_sub(a),
                _ => 0,
            };
            span >= self.opts.block_span_ms || st.head.samples >= self.opts.max_head_samples
        };
        if due { self.flush() } else { Ok(()) }
    }

    /// Writes the head out as a block, deletes the log it covers and applies retention.
    pub fn flush(&self) -> Result<()> {
        let mut guard = self.state.write().map_err(poisoned)?;
        let st = &mut *guard;
        if st.head.samples == 0 {
            return Ok(());
        }
        let upto = st.wal.rotate()?;
        let open: Vec<Option<RawChunk>> = st
            .head
            .series
            .iter()
            .enumerate()
            .map(|(i, h)| {
                h.as_ref()
                    .and_then(|h| h.open_chunk(st.last_t.get(i).copied().unwrap_or(Ts::MIN)))
            })
            .collect();
        let mut series: Vec<(&Labels, Vec<ChunkSrc<'_>>)> = Vec::new();
        for (i, h) in st.head.series.iter().enumerate() {
            let Some(h) = h else { continue };
            let Some(labels) = st.index.labels(i as SeriesId) else {
                continue;
            };
            let mut chunks: Vec<ChunkSrc<'_>> = h.done.iter().map(chunk_src).collect();
            if let Some(Some(c)) = open.get(i) {
                chunks.push(chunk_src(c));
            }
            if !chunks.is_empty() {
                series.push((labels, chunks));
            }
        }
        let seq = st.next_block;
        let path = block::write(&block_dir(&self.dir), seq, upto, series)?;
        let index = &mut st.index;
        let b = Block::open(&path, seq, &mut |labels| index.insert(&labels))?;
        st.blocks.push(b);
        st.next_block += 1;
        st.head = Head::default();
        Wal::delete_before(&wal_dir(&self.dir), upto)?;
        self.apply_retention(st)
    }

    fn apply_retention(&self, st: &mut State) -> Result<()> {
        let Some(newest) = st.max_t else {
            return Ok(());
        };
        let cutoff = newest.saturating_sub(self.opts.retention_ms);
        let before = st.blocks.len();
        let (old, keep): (Vec<Block>, Vec<Block>) = std::mem::take(&mut st.blocks)
            .into_iter()
            .partition(|b| b.meta.max_t < cutoff);
        st.blocks = keep;
        for b in &old {
            fs::remove_file(&b.path)?;
        }
        if st.blocks.len() == before {
            return Ok(());
        }
        let mut alive: HashSet<SeriesId> = st.blocks.iter().flat_map(Block::series_ids).collect();
        alive.extend(
            st.head
                .series
                .iter()
                .enumerate()
                .filter(|(_, h)| h.is_some())
                .map(|(i, _)| i as u32),
        );
        let dead: Vec<SeriesId> = st.index.ids().filter(|id| !alive.contains(id)).collect();
        for id in dead {
            st.index.remove(id);
            set_last(&mut st.last_t, id, Ts::MIN);
        }
        st.index.gc_strings();
        Ok(())
    }

    /// Series matching `matchers` with the chunks that overlap `[min_t, max_t]`.
    pub fn select(&self, matchers: &[Matcher], min_t: Ts, max_t: Ts) -> Result<Vec<SeriesChunks>> {
        let st = self.state.read().map_err(poisoned)?;
        let ids = st.index.select(matchers)?;
        if ids.len() > self.opts.query.max_series {
            return Err(Error::limit(format!(
                "selector matches {} series, the limit is {}",
                ids.len(),
                self.opts.query.max_series
            )));
        }
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(labels) = st.index.labels(id) else {
                continue;
            };
            let mut chunks = Vec::new();
            for b in &st.blocks {
                if b.meta.max_t >= min_t && b.meta.min_t <= max_t {
                    chunks.extend(b.read_chunks(id, min_t, max_t)?);
                }
            }
            if let Some(Some(h)) = st.head.series.get(id as usize) {
                let last = st.last_t.get(id as usize).copied().unwrap_or(Ts::MIN);
                let overlaps = |c: &RawChunk| c.max_t >= min_t && c.min_t <= max_t;
                chunks.extend(h.done.iter().filter(|c| overlaps(c)).cloned());
                chunks.extend(h.open_chunk(last).filter(overlaps));
            }
            chunks.sort_by_key(|c| c.min_t);
            if !chunks.is_empty() {
                out.push(SeriesChunks {
                    id,
                    labels: labels.clone(),
                    chunks,
                });
            }
        }
        Ok(out)
    }

    /// Distinct values of a label.
    pub fn label_values(&self, name: &str) -> Result<Vec<String>> {
        Ok(self
            .state
            .read()
            .map_err(poisoned)?
            .index
            .label_values(name))
    }

    /// Counters and sizes.
    pub fn stats(&self) -> Result<Stats> {
        let st = self.state.read().map_err(poisoned)?;
        let head_bytes: usize = st
            .head
            .series
            .iter()
            .flatten()
            .map(|h| h.enc.byte_len() + h.done.iter().map(|c| c.bytes.len()).sum::<usize>())
            .sum();
        Ok(Stats {
            series: st.index.len() as u64,
            head_samples: st.head.samples,
            head_bytes: head_bytes as u64,
            blocks: st.blocks.len() as u64,
            block_bytes: st.blocks.iter().map(|b| b.bytes).sum(),
            block_samples: st.blocks.iter().map(|b| b.meta.samples).sum(),
            ingested: st.ingested,
            min_t: st
                .blocks
                .iter()
                .map(|b| b.meta.min_t)
                .chain(st.head.min_t)
                .min(),
            max_t: st.max_t,
        })
    }
}

fn chunk_src(c: &RawChunk) -> ChunkSrc<'_> {
    ChunkSrc {
        min_t: c.min_t,
        max_t: c.max_t,
        count: c.count,
        bytes: &c.bytes,
    }
}

fn set_last(v: &mut Vec<Ts>, id: SeriesId, t: Ts) {
    let i = id as usize;
    if v.len() <= i {
        v.resize(i + 1, Ts::MIN);
    }
    if let Some(slot) = v.get_mut(i) {
        *slot = t;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_frees_the_directory_while_a_copy_of_the_lock_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), Options::default()).unwrap();
        // What a program being started by another thread holds for a moment.
        let copy = db._lock.0.try_clone().unwrap();
        assert!(
            Db::open(dir.path(), Options::default()).is_err(),
            "one user at a time"
        );
        drop(db);
        Db::open(dir.path(), Options::default()).unwrap();
        drop(copy);
    }

    fn labels(name: &str, i: u32) -> Labels {
        Labels::from_pairs([("__name__", name.to_owned()), ("i", i.to_string())])
    }

    fn row(name: &str, i: u32, t: Ts, v: f64) -> Row {
        Row {
            labels: labels(name, i),
            t,
            v,
        }
    }

    fn all(db: &Db, name: &str) -> Vec<(String, Vec<(Ts, f64)>)> {
        let m = Matcher::eq("__name__", name);
        let mut out: Vec<_> = db
            .select(&[m], i64::MIN, i64::MAX)
            .unwrap()
            .into_iter()
            .map(|s| {
                let v = s
                    .samples(i64::MIN, i64::MAX)
                    .unwrap()
                    .iter()
                    .map(|x| (x.t, x.v))
                    .collect();
                (s.labels.to_string(), v)
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    #[test]
    fn append_select_and_ordering_rules() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), Options::default()).unwrap();
        let rep = db
            .append(&[
                row("m", 1, 1000, 1.0),
                row("m", 1, 2000, 2.0),
                row("m", 1, 2000, 9.0),
                row("m", 1, 1500, 5.0),
            ])
            .unwrap();
        assert_eq!((rep.accepted, rep.duplicate, rep.out_of_order), (2, 1, 1));
        assert_eq!(
            all(&db, "m"),
            [(r#"m{i="1"}"#.to_owned(), vec![(1000, 1.0), (2000, 2.0)])]
        );
    }

    #[test]
    fn the_log_restores_the_head_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        {
            let db = Db::open(dir.path(), Options::default()).unwrap();
            for t in 0..300 {
                db.append(&[
                    row("m", 0, t * 1000, t as f64),
                    row("m", 1, t * 1000, -(t as f64)),
                ])
                .unwrap();
            }
        }
        let db = Db::open(dir.path(), Options::default()).unwrap();
        let got = all(&db, "m");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].1.len(), 300);
        assert_eq!(got[1].1[299], (299_000, -299.0));
        assert_eq!(db.stats().unwrap().series, 2);
    }

    #[test]
    fn flush_makes_a_block_and_keeps_the_data_readable_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let expect: Vec<(Ts, f64)> = (0..500).map(|t| (t * 1000, (t * t) as f64)).collect();
        {
            let db = Db::open(dir.path(), Options::default()).unwrap();
            for (t, v) in &expect[..300] {
                db.append(&[row("m", 0, *t, *v)]).unwrap();
            }
            db.flush().unwrap();
            let s = db.stats().unwrap();
            assert_eq!((s.blocks, s.head_samples, s.block_samples), (1, 0, 300));
            assert!(wal::list_segments(&wal_dir(dir.path())).unwrap().len() <= 1);
            for (t, v) in &expect[300..] {
                db.append(&[row("m", 0, *t, *v)]).unwrap();
            }
            assert_eq!(all(&db, "m")[0].1, expect);
        }
        let db = Db::open(dir.path(), Options::default()).unwrap();
        assert_eq!(all(&db, "m")[0].1, expect);
        // A sample older than the last block is still rejected after the restart.
        let rep = db.append(&[row("m", 0, 10_000, 1.0)]).unwrap();
        assert_eq!(rep.out_of_order, 1);
    }

    #[test]
    fn a_full_head_is_cut_into_a_block_automatically() {
        let dir = tempfile::tempdir().unwrap();
        let opts = Options {
            block_span_ms: 100_000,
            ..Options::default()
        };
        let db = Db::open(dir.path(), opts).unwrap();
        for t in 0..250 {
            db.append(&[row("m", 0, t * 1000, 1.0)]).unwrap();
        }
        assert!(db.stats().unwrap().blocks >= 2);
        assert_eq!(all(&db, "m")[0].1.len(), 250);
    }

    #[test]
    fn retention_deletes_old_blocks_and_forgets_their_series() {
        let dir = tempfile::tempdir().unwrap();
        let opts = Options {
            retention_ms: 10_000,
            ..Options::default()
        };
        let db = Db::open(dir.path(), opts).unwrap();
        db.append(&[row("old", 0, 1000, 1.0)]).unwrap();
        db.flush().unwrap();
        db.append(&[row("new", 0, 100_000, 1.0)]).unwrap();
        db.flush().unwrap();
        let s = db.stats().unwrap();
        assert_eq!((s.blocks, s.series), (1, 1));
        assert!(all(&db, "old").is_empty());
        assert_eq!(all(&db, "new").len(), 1);
    }

    #[test]
    fn limits_stop_runaway_series_and_labels() {
        let dir = tempfile::tempdir().unwrap();
        let limits = Limits {
            max_series: 3,
            max_label_value: 8,
            ..Limits::default()
        };
        let db = Db::open(
            dir.path(),
            Options {
                limits,
                ..Options::default()
            },
        )
        .unwrap();
        let mut rows: Vec<Row> = (0..5).map(|i| row("m", i, 1000, 1.0)).collect();
        rows.push(Row {
            labels: Labels::from_pairs([("__name__", "x"), ("a", "far too long")]),
            t: 1,
            v: 1.0,
        });
        let rep = db.append(&rows).unwrap();
        assert_eq!((rep.accepted, rep.series_limit, rep.invalid), (3, 2, 1));
        assert_eq!(db.stats().unwrap().series, 3);
    }

    #[test]
    fn a_second_open_of_the_same_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let _db = Db::open(dir.path(), Options::default()).unwrap();
        assert!(Db::open(dir.path(), Options::default()).is_err());
    }

    #[test]
    fn append_refs_matches_append() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), Options::default()).unwrap();
        let id = db.series_ref(&labels("m", 1)).unwrap();
        db.append_refs(&[(id, 1, 1.0), (id, 2, f64::NAN), (id, 3, -0.0)])
            .unwrap();
        let got = all(&db, "m");
        assert_eq!(got[0].1.len(), 3);
        assert!(got[0].1[1].1.is_nan());
        assert_eq!(got[0].1[2].1.to_bits(), (-0.0f64).to_bits());
    }

    #[test]
    fn leftover_temporary_blocks_are_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        drop(Db::open(dir.path(), Options::default()).unwrap());
        let tmp = block_dir(dir.path()).join("00000009.blk.tmp");
        fs::write(&tmp, b"half a block").unwrap();
        drop(Db::open(dir.path(), Options::default()).unwrap());
        assert!(!tmp.exists());
    }
}
