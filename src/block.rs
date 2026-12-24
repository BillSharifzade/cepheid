//! Immutable on-disk blocks.
//!
//! ```text
//! magic | chunk bytes ... | series table | table offset, length, crc32 | magic
//! ```
//! The series table lists every series with the position, time range, sample count and
//! checksum of each of its chunks, so a query reads only the chunks it needs. A block is
//! written to a temporary file, synced, renamed and the directory synced, so a crash leaves
//! either no block or a complete one.

#![deny(clippy::indexing_slicing)]

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::bytes::{ByteReader, put_str16};
use crate::codec::{self, MAX_CHUNK_SAMPLES};
use crate::error::{Error, Result};
use crate::index::SeriesId;
use crate::model::Labels;
use crate::wal::sync_dir;

const MAGIC: &[u8; 8] = b"CPHDBLK1";
const FOOTER: usize = 8 + 8 + 4 + 8;
/// Largest table a reader will load.
const MAX_TABLE: u64 = 1 << 30;
/// Bytes one chunk entry takes in the table.
const CHUNK_ENTRY: usize = 8 + 8 + 4 + 8 + 4 + 4;

/// An encoded chunk with its time range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawChunk {
    /// First timestamp.
    pub min_t: i64,
    /// Last timestamp.
    pub max_t: i64,
    /// Number of samples.
    pub count: u32,
    /// Gorilla-encoded bytes.
    pub bytes: Vec<u8>,
}

impl RawChunk {
    /// Decodes every sample.
    pub fn decode(&self) -> Result<Vec<(i64, f64)>> {
        codec::decode_all(&self.bytes, self.count)
    }
}

/// A chunk borrowed for writing.
#[derive(Debug, Clone, Copy)]
pub struct ChunkSrc<'a> {
    /// First timestamp.
    pub min_t: i64,
    /// Last timestamp.
    pub max_t: i64,
    /// Number of samples.
    pub count: u32,
    /// Gorilla-encoded bytes.
    pub bytes: &'a [u8],
}

/// Where one chunk lives in the file.
#[derive(Debug, Clone, Copy)]
struct ChunkMeta {
    min_t: i64,
    max_t: i64,
    count: u32,
    offset: u64,
    len: u32,
    crc: u32,
}

/// Summary of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockMeta {
    /// Earliest sample.
    pub min_t: i64,
    /// Latest sample.
    pub max_t: i64,
    /// Every WAL segment below this number is contained in the block.
    pub wal_upto: u64,
    /// Number of series.
    pub series: u32,
    /// Number of samples.
    pub samples: u64,
}

/// Path of block number `seq`.
pub fn block_path(dir: &Path, seq: u64) -> PathBuf {
    dir.join(format!("{seq:08}.blk"))
}

/// Writes a block atomically and returns its path. `series` yields each series' labels and
/// its chunks in time order.
pub fn write<'a, I>(dir: &Path, seq: u64, wal_upto: u64, series: I) -> Result<PathBuf>
where
    I: IntoIterator<Item = (&'a Labels, Vec<ChunkSrc<'a>>)>,
{
    let final_path = block_path(dir, seq);
    let tmp_path = final_path.with_extension("blk.tmp");
    let mut w = BufWriter::new(File::create(&tmp_path)?);
    w.write_all(MAGIC)?;
    let mut offset = MAGIC.len() as u64;
    let mut table: Vec<u8> = Vec::new();
    let (mut min_t, mut max_t, mut samples, mut nseries) = (i64::MAX, i64::MIN, 0u64, 0u32);
    for (labels, chunks) in series {
        put_labels(&mut table, labels);
        table.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
        for c in chunks {
            w.write_all(c.bytes)?;
            table.extend_from_slice(&c.min_t.to_le_bytes());
            table.extend_from_slice(&c.max_t.to_le_bytes());
            table.extend_from_slice(&c.count.to_le_bytes());
            table.extend_from_slice(&offset.to_le_bytes());
            table.extend_from_slice(&(c.bytes.len() as u32).to_le_bytes());
            table.extend_from_slice(&crc32fast::hash(c.bytes).to_le_bytes());
            offset += c.bytes.len() as u64;
            min_t = min_t.min(c.min_t);
            max_t = max_t.max(c.max_t);
            samples += u64::from(c.count);
        }
        nseries += 1;
    }
    let mut head = Vec::with_capacity(36 + table.len());
    head.extend_from_slice(&min_t.to_le_bytes());
    head.extend_from_slice(&max_t.to_le_bytes());
    head.extend_from_slice(&wal_upto.to_le_bytes());
    head.extend_from_slice(&nseries.to_le_bytes());
    head.extend_from_slice(&samples.to_le_bytes());
    head.extend_from_slice(&table);
    w.write_all(&head)?;
    w.write_all(&offset.to_le_bytes())?;
    w.write_all(&(head.len() as u64).to_le_bytes())?;
    w.write_all(&crc32fast::hash(&head).to_le_bytes())?;
    w.write_all(MAGIC)?;
    let file = w.into_inner().map_err(|e| Error::Io(e.into_error()))?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, &final_path)?;
    sync_dir(dir)?;
    Ok(final_path)
}

fn put_labels(out: &mut Vec<u8>, labels: &Labels) {
    out.extend_from_slice(&(labels.len() as u16).to_le_bytes());
    for (k, v) in labels.iter() {
        put_str16(out, k);
        put_str16(out, v);
    }
}

/// An open block. Chunk bytes stay on disk and are read on demand.
#[derive(Debug)]
pub struct Block {
    /// Position in the sequence of blocks.
    pub seq: u64,
    /// File path.
    pub path: PathBuf,
    /// Summary.
    pub meta: BlockMeta,
    /// File size in bytes.
    pub bytes: u64,
    file: File,
    /// `(series, first chunk, end chunk)` ordered by series id.
    series: Vec<(SeriesId, u32, u32)>,
    chunks: Vec<ChunkMeta>,
}

impl Block {
    /// Opens and validates a block. `resolve` maps each series' labels to its id.
    pub fn open(
        path: &Path,
        seq: u64,
        resolve: &mut dyn FnMut(Labels) -> SeriesId,
    ) -> Result<Self> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        let bad = |what: &str| Error::corrupt(format!("{}: {what}", path.display()));
        if size < (MAGIC.len() + FOOTER) as u64 {
            return Err(bad("file is too short"));
        }
        let mut footer = [0u8; FOOTER];
        file.read_exact_at(&mut footer, size - FOOTER as u64)?;
        let mut r = ByteReader::new(&footer);
        let table_off = r.u64()?;
        let table_len = r.u64()?;
        let table_crc = r.u32()?;
        if r.take(8)? != MAGIC {
            return Err(bad("bad footer"));
        }
        let table_end = table_off
            .checked_add(table_len)
            .ok_or_else(|| bad("table overflows"))?;
        if table_len > MAX_TABLE || table_end != size - FOOTER as u64 || table_off < 8 {
            return Err(bad("table position is inconsistent"));
        }
        let mut head = [0u8; 8];
        file.read_exact_at(&mut head, 0)?;
        if &head != MAGIC {
            return Err(bad("bad header"));
        }
        let mut table = vec![0u8; table_len as usize];
        file.read_exact_at(&mut table, table_off)?;
        if crc32fast::hash(&table) != table_crc {
            return Err(bad("table checksum mismatch"));
        }
        let mut r = ByteReader::new(&table);
        let meta = BlockMeta {
            min_t: r.i64()?,
            max_t: r.i64()?,
            wal_upto: r.u64()?,
            series: r.u32()?,
            samples: r.u64()?,
        };
        let mut series = Vec::new();
        let mut chunks = Vec::new();
        for _ in 0..meta.series {
            let n = usize::from(r.u16()?);
            let mut pairs = Vec::with_capacity(n.min(64));
            for _ in 0..n {
                pairs.push((r.str16()?, r.str16()?));
            }
            let id = resolve(Labels::from_pairs(pairs));
            let nchunks = r.u32()? as usize;
            if nchunks > r.remaining() / CHUNK_ENTRY {
                return Err(bad("chunk count exceeds table size"));
            }
            let first = chunks.len() as u32;
            for _ in 0..nchunks {
                let c = ChunkMeta {
                    min_t: r.i64()?,
                    max_t: r.i64()?,
                    count: r.u32()?,
                    offset: r.u64()?,
                    len: r.u32()?,
                    crc: r.u32()?,
                };
                let end = c.offset.checked_add(u64::from(c.len));
                if c.count > MAX_CHUNK_SAMPLES || c.offset < 8 || end.is_none_or(|e| e > table_off)
                {
                    return Err(bad("chunk lies outside the data region"));
                }
                chunks.push(c);
            }
            series.push((id, first, chunks.len() as u32));
        }
        series.sort_unstable_by_key(|s| s.0);
        Ok(Self {
            seq,
            path: path.to_owned(),
            meta,
            bytes: size,
            file,
            series,
            chunks,
        })
    }

    /// Ids of the series stored here.
    pub fn series_ids(&self) -> impl Iterator<Item = SeriesId> + '_ {
        self.series.iter().map(|s| s.0)
    }

    fn chunk_metas(&self, id: SeriesId) -> &[ChunkMeta] {
        let Ok(i) = self.series.binary_search_by_key(&id, |s| s.0) else {
            return &[];
        };
        let Some((_, a, b)) = self.series.get(i) else {
            return &[];
        };
        self.chunks
            .get(*a as usize..*b as usize)
            .unwrap_or_default()
    }

    /// Latest timestamp stored for a series.
    pub fn last_t(&self, id: SeriesId) -> Option<i64> {
        self.chunk_metas(id).iter().map(|c| c.max_t).max()
    }

    /// Reads the chunks of `id` that overlap `[min_t, max_t]`, verifying each checksum.
    pub fn read_chunks(&self, id: SeriesId, min_t: i64, max_t: i64) -> Result<Vec<RawChunk>> {
        let mut out = Vec::new();
        for c in self
            .chunk_metas(id)
            .iter()
            .filter(|c| c.max_t >= min_t && c.min_t <= max_t)
        {
            let mut bytes = vec![0u8; c.len as usize];
            self.file.read_exact_at(&mut bytes, c.offset)?;
            if crc32fast::hash(&bytes) != c.crc {
                return Err(Error::corrupt(format!(
                    "{}: chunk checksum mismatch at {}",
                    self.path.display(),
                    c.offset
                )));
            }
            out.push(RawChunk {
                min_t: c.min_t,
                max_t: c.max_t,
                count: c.count,
                bytes,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Encoder;

    fn chunk(start: i64, n: u32) -> RawChunk {
        let mut e = Encoder::new();
        for i in 0..n {
            e.push(start + i64::from(i) * 1000, f64::from(i) * 1.5);
        }
        RawChunk {
            min_t: start,
            max_t: start + i64::from(n - 1) * 1000,
            count: n,
            bytes: e.bytes().to_vec(),
        }
    }

    fn write_fixture(dir: &Path) -> (PathBuf, Vec<(Labels, Vec<RawChunk>)>) {
        let a = Labels::from_pairs([("__name__", "a")]);
        let b = Labels::from_pairs([("__name__", "b"), ("x", "y")]);
        let data = vec![
            (a, vec![chunk(0, 10), chunk(100_000, 5)]),
            (b, vec![chunk(0, 3)]),
        ];
        let path = write(
            dir,
            1,
            7,
            data.iter().map(|(l, cs)| {
                let src = cs
                    .iter()
                    .map(|c| ChunkSrc {
                        min_t: c.min_t,
                        max_t: c.max_t,
                        count: c.count,
                        bytes: &c.bytes,
                    })
                    .collect();
                (l, src)
            }),
        )
        .unwrap();
        (path, data)
    }

    fn open(path: &Path) -> Result<(Block, Vec<Labels>)> {
        let mut seen = Vec::new();
        let b = Block::open(path, 1, &mut |l| {
            seen.push(l);
            (seen.len() - 1) as SeriesId
        })?;
        Ok((b, seen))
    }

    #[test]
    fn write_then_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let (path, data) = write_fixture(dir.path());
        let (b, seen) = open(&path).unwrap();
        assert_eq!(seen, [data[0].0.clone(), data[1].0.clone()]);
        assert_eq!(b.meta.wal_upto, 7);
        assert_eq!(b.meta.series, 2);
        assert_eq!(b.meta.samples, 18);
        assert_eq!((b.meta.min_t, b.meta.max_t), (0, 104_000));
        assert_eq!(b.read_chunks(0, i64::MIN, i64::MAX).unwrap(), data[0].1);
        assert_eq!(b.read_chunks(0, 100_000, 200_000).unwrap(), data[0].1[1..]);
        assert!(b.read_chunks(0, 50_000, 60_000).unwrap().is_empty());
        assert!(b.read_chunks(9, 0, 1).unwrap().is_empty());
        assert_eq!(b.last_t(0), Some(104_000));
        assert_eq!(
            b.read_chunks(1, 0, 10).unwrap()[0].decode().unwrap().len(),
            3
        );
    }

    #[test]
    fn every_truncation_and_bit_flip_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = write_fixture(dir.path());
        let good = fs::read(&path).unwrap();
        for cut in 0..good.len() {
            fs::write(&path, &good[..cut]).unwrap();
            assert!(
                open(&path).is_err(),
                "truncated to {cut} bytes was accepted"
            );
        }
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 0x10;
            fs::write(&path, &bad).unwrap();
            let outcome = open(&path).and_then(|(b, _)| {
                let mut n = 0;
                for id in 0..2 {
                    n += b.read_chunks(id, i64::MIN, i64::MAX)?.len();
                }
                Ok(n)
            });
            assert!(outcome.is_err(), "flip at byte {at} slipped through");
        }
    }

    #[test]
    fn leaves_no_temporary_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
