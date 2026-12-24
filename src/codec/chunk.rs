//! Gorilla-style sample chunks.
//!
//! Timestamps are stored as delta-of-delta, values as the XOR with the previous value
//! (Pelkonen et al., "Gorilla: A Fast, Scalable, In-Memory Time Series Database", VLDB 2015).
//! The coding is total: every `i64` timestamp sequence and every `f64` bit pattern
//! (NaN payloads, infinities, negative zero) round-trips exactly. Arithmetic on timestamps
//! wraps, so even absurd sequences are reproduced.

use super::bits::{BitReader, BitWriter};
use crate::error::{Error, Result};

/// Most samples a decoder accepts in one chunk.
pub const MAX_CHUNK_SAMPLES: u32 = 1 << 12;

/// Widths of the delta-of-delta buckets (after zigzag), selected by a unary prefix.
const DOD_WIDTHS: [u32; 3] = [7, 12, 20];
const NO_WINDOW: u32 = u32::MAX;

fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn unzigzag(z: u64) -> i64 {
    ((z >> 1) as i64) ^ -((z & 1) as i64)
}

/// Builds a chunk one sample at a time.
#[derive(Debug, Clone)]
pub struct Encoder {
    w: BitWriter,
    count: u32,
    t: i64,
    delta: i64,
    v: u64,
    leading: u32,
    trailing: u32,
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Encoder {
    /// An empty chunk.
    pub fn new() -> Self {
        Self {
            w: BitWriter::new(),
            count: 0,
            t: 0,
            delta: 0,
            v: 0,
            leading: NO_WINDOW,
            trailing: 0,
        }
    }

    /// Samples appended so far.
    pub fn count(&self) -> u32 {
        self.count
    }

    /// The encoded bytes so far. Valid for decoding with [`Encoder::count`] samples.
    pub fn bytes(&self) -> &[u8] {
        self.w.bytes()
    }

    /// Bytes currently held, for memory accounting.
    pub fn byte_len(&self) -> usize {
        self.w.bytes().len()
    }

    /// Appends one sample.
    pub fn push(&mut self, t: i64, v: f64) {
        let bits = v.to_bits();
        if self.count == 0 {
            self.w.write_bits(t as u64, 64);
            self.w.write_bits(bits, 64);
        } else {
            let delta = t.wrapping_sub(self.t);
            self.write_dod(delta.wrapping_sub(self.delta));
            self.delta = delta;
            self.write_value(bits);
        }
        self.t = t;
        self.v = bits;
        self.count += 1;
    }

    fn write_dod(&mut self, dod: i64) {
        let z = zigzag(dod);
        if z == 0 {
            self.w.write_bit(false);
            return;
        }
        for (i, width) in DOD_WIDTHS.iter().enumerate() {
            if z < (1u64 << width) {
                // i+1 ones, then a zero, then the payload.
                for _ in 0..=i {
                    self.w.write_bit(true);
                }
                self.w.write_bit(false);
                self.w.write_bits(z, *width);
                return;
            }
        }
        self.w.write_bits(0b1111, 4);
        self.w.write_bits(z, 64);
    }

    fn write_value(&mut self, bits: u64) {
        let xor = bits ^ self.v;
        if xor == 0 {
            self.w.write_bit(false);
            return;
        }
        self.w.write_bit(true);
        let leading = xor.leading_zeros().min(31);
        let trailing = xor.trailing_zeros();
        if self.leading != NO_WINDOW && leading >= self.leading && trailing >= self.trailing {
            self.w.write_bit(false);
            let width = 64 - self.leading - self.trailing;
            self.w.write_bits(xor >> self.trailing, width);
        } else {
            self.w.write_bit(true);
            let width = 64 - leading - trailing;
            self.w.write_bits(u64::from(leading), 5);
            self.w.write_bits(u64::from(width - 1), 6);
            self.w.write_bits(xor >> trailing, width);
            self.leading = leading;
            self.trailing = trailing;
        }
    }
}

/// Reads samples back from the bytes of a chunk.
#[derive(Debug, Clone)]
pub struct Decoder<'a> {
    r: BitReader<'a>,
    total: u32,
    read: u32,
    t: i64,
    delta: i64,
    v: u64,
    leading: u32,
    trailing: u32,
}

impl<'a> Decoder<'a> {
    /// Prepares to read `count` samples from `bytes`.
    ///
    /// Fails when `count` is larger than the data could possibly hold, so a hostile count
    /// cannot make the caller allocate much more than the input size.
    pub fn new(bytes: &'a [u8], count: u32) -> Result<Self> {
        if count > MAX_CHUNK_SAMPLES {
            return Err(Error::corrupt(format!("chunk claims {count} samples")));
        }
        let bits = bytes.len().saturating_mul(8);
        // First sample takes 128 bits, every later one at least 2.
        let needed = if count == 0 {
            0
        } else {
            128 + 2 * (count as usize - 1)
        };
        if bits < needed {
            return Err(Error::corrupt("chunk is shorter than its sample count"));
        }
        Ok(Self {
            r: BitReader::new(bytes),
            total: count,
            read: 0,
            t: 0,
            delta: 0,
            v: 0,
            leading: NO_WINDOW,
            trailing: 0,
        })
    }

    /// Samples still to come.
    pub fn remaining(&self) -> u32 {
        self.total - self.read
    }

    /// Returns the next sample, or `None` after `count` samples.
    pub fn next_sample(&mut self) -> Result<Option<(i64, f64)>> {
        if self.read == self.total {
            return Ok(None);
        }
        if self.read == 0 {
            self.t = self.r.read_bits(64)? as i64;
            self.v = self.r.read_bits(64)?;
        } else {
            let dod = self.read_dod()?;
            self.delta = self.delta.wrapping_add(dod);
            self.t = self.t.wrapping_add(self.delta);
            self.v ^= self.read_xor()?;
        }
        self.read += 1;
        Ok(Some((self.t, f64::from_bits(self.v))))
    }

    fn read_dod(&mut self) -> Result<i64> {
        let mut ones = 0usize;
        while ones < 4 && self.r.read_bit()? {
            ones += 1;
        }
        let z = match ones {
            0 => return Ok(0),
            4 => self.r.read_bits(64)?,
            n => match DOD_WIDTHS.get(n - 1) {
                Some(width) => self.r.read_bits(*width)?,
                None => return Err(Error::corrupt("bad delta-of-delta prefix")),
            },
        };
        Ok(unzigzag(z))
    }

    fn read_xor(&mut self) -> Result<u64> {
        if !self.r.read_bit()? {
            return Ok(0);
        }
        if self.r.read_bit()? {
            let leading = self.r.read_bits(5)? as u32;
            let width = self.r.read_bits(6)? as u32 + 1;
            if leading + width > 64 {
                return Err(Error::corrupt("xor window exceeds 64 bits"));
            }
            self.leading = leading;
            self.trailing = 64 - leading - width;
        } else if self.leading == NO_WINDOW {
            return Err(Error::corrupt("xor reuses a window that was never set"));
        }
        let width = 64 - self.leading - self.trailing;
        Ok(self.r.read_bits(width)? << self.trailing)
    }
}

/// Decodes a whole chunk.
pub fn decode_all(bytes: &[u8], count: u32) -> Result<Vec<(i64, f64)>> {
    let mut d = Decoder::new(bytes, count)?;
    let mut out = Vec::with_capacity(count as usize);
    while let Some(s) = d.next_sample()? {
        out.push(s);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn encode(samples: &[(i64, f64)]) -> Vec<u8> {
        let mut e = Encoder::new();
        for (t, v) in samples {
            e.push(*t, *v);
        }
        e.bytes().to_vec()
    }

    fn same(a: &[(i64, f64)], b: &[(i64, f64)]) -> bool {
        a.len() == b.len()
            && a.iter()
                .zip(b)
                .all(|(x, y)| x.0 == y.0 && x.1.to_bits() == y.1.to_bits())
    }

    /// Every f64 bit pattern, including NaN payloads.
    fn any_f64() -> impl Strategy<Value = f64> {
        prop_oneof![
            4 => any::<u64>().prop_map(f64::from_bits),
            1 => Just(f64::NAN),
            1 => Just(-0.0),
            1 => Just(0.0),
            1 => Just(f64::INFINITY),
            1 => Just(f64::NEG_INFINITY),
            1 => Just(f64::MIN_POSITIVE / 2.0),
            1 => Just(f64::from_bits(0x7ff0_0000_0000_0001)),
            4 => (-1000i32..1000).prop_map(|v| f64::from(v) * 0.25),
        ]
    }

    proptest! {
        #[test]
        fn round_trips_every_bit_pattern_and_any_timestamps(
            samples in proptest::collection::vec((any::<i64>(), any_f64()), 0..300)
        ) {
            let bytes = encode(&samples);
            let back = decode_all(&bytes, samples.len() as u32).unwrap();
            prop_assert!(same(&samples, &back));
        }

        #[test]
        fn round_trips_irregular_scrape_times(
            start in 0i64..2_000_000_000_000,
            jitter in proptest::collection::vec(-40i64..4000, 1..400),
            values in proptest::collection::vec(any_f64(), 400),
        ) {
            let mut t = start;
            let samples: Vec<(i64, f64)> = jitter
                .iter()
                .zip(&values)
                .map(|(j, v)| { t += 15_000 + j; (t, *v) })
                .collect();
            let bytes = encode(&samples);
            let back = decode_all(&bytes, samples.len() as u32).unwrap();
            prop_assert!(same(&samples, &back));
        }

        #[test]
        fn hostile_bytes_never_panic(
            bytes in proptest::collection::vec(any::<u8>(), 0..200),
            count in 0u32..6000,
        ) {
            if let Ok(out) = decode_all(&bytes, count) {
                prop_assert_eq!(out.len(), count as usize);
            }
        }

        #[test]
        fn damaged_chunks_never_panic(
            samples in proptest::collection::vec((any::<i64>(), any_f64()), 1..100),
            flips in proptest::collection::vec((any::<usize>(), 0u8..8), 0..8),
            cut in any::<usize>(),
            claimed in 0u32..200,
        ) {
            let mut bytes = encode(&samples);
            for (at, bit) in flips {
                let n = bytes.len();
                if let Some(b) = bytes.get_mut(at % n) { *b ^= 1 << bit; }
            }
            bytes.truncate(cut % (bytes.len() + 1));
            let _ = decode_all(&bytes, claimed);
        }
    }

    #[test]
    fn steady_scrapes_cost_a_few_bits() {
        let samples: Vec<(i64, f64)> = (0..120)
            .map(|i| (1_700_000_000_000 + i * 15_000, 42.0))
            .collect();
        let bytes = encode(&samples);
        // 128 bits for the first sample, 25 bits for the first delta, then 2 bits per sample.
        assert!(bytes.len() <= 16 + 4 + 120 / 4, "got {}", bytes.len());
    }

    #[test]
    fn rejects_an_absurd_count() {
        assert!(Decoder::new(&[0u8; 16], MAX_CHUNK_SAMPLES + 1).is_err());
        assert!(Decoder::new(&[0u8; 16], 3000).is_err());
    }

    #[test]
    fn zigzag_is_a_bijection_at_the_edges() {
        for v in [0, 1, -1, i64::MAX, i64::MIN, 12345, -12345] {
            assert_eq!(unzigzag(zigzag(v)), v);
        }
    }
}
