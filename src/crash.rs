//! The deterministic sample stream used by the crash-recovery test.
//!
//! Batch `n` holds one sample for every series at time `n * 1000`, with a value computed from
//! the batch and series numbers. After a kill, the database must hold batches `0..k` for some
//! `k` at least as large as the last batch that was reported durable, and nothing else.

use crate::db::Db;
use crate::error::Result;
use crate::index::Matcher;

/// Series written in every batch.
pub const SERIES: usize = 5;

/// Rows of batch `n`: `(series, timestamp, value)`.
pub fn batch(n: u64) -> Vec<(usize, i64, f64)> {
    (0..SERIES)
        .map(|i| (i, n as i64 * 1000, value(n, i)))
        .collect()
}

/// The value of series `i` in batch `n`.
pub fn value(n: u64, i: usize) -> f64 {
    (n * 7 + i as u64 * 13) as f64 + 0.5
}

/// How many whole batches the database holds, checking that each is exactly as written.
/// Fails if any series disagrees with the stream or the series have different lengths.
pub fn recovered_batches(db: &Db) -> Result<u64> {
    let mut lens = Vec::new();
    for sc in db.select(&[Matcher::eq("__name__", "crash")], i64::MIN, i64::MAX)? {
        let i: usize = sc
            .labels
            .get("n")
            .and_then(|n| n.parse().ok())
            .unwrap_or(usize::MAX);
        let samples = sc.samples(i64::MIN, i64::MAX)?;
        for (k, s) in samples.iter().enumerate() {
            if s.t != k as i64 * 1000 || s.v.to_bits() != value(k as u64, i).to_bits() {
                return Err(crate::Error::corrupt(format!(
                    "series {i} sample {k} is wrong"
                )));
            }
        }
        lens.push(samples.len() as u64);
    }
    match lens.iter().max() {
        None => Ok(0),
        Some(max) if lens.len() == SERIES && lens.iter().min() == Some(max) => Ok(*max),
        // A batch is one append, so a partial batch can only appear if the append was torn.
        Some(_) => Err(crate::Error::corrupt(format!(
            "series have unequal lengths {lens:?}"
        ))),
    }
}
