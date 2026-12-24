//! MSB-first bit streams.

use crate::error::{Error, Result};

/// Appends bits to a growing byte buffer.
#[derive(Debug, Default, Clone)]
pub struct BitWriter {
    buf: Vec<u8>,
    /// Bits used in the last byte; zero means the next write starts a new byte.
    used: u8,
}

impl BitWriter {
    /// An empty writer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Writes one bit.
    pub fn write_bit(&mut self, bit: bool) {
        self.write_bits(u64::from(bit), 1);
    }

    /// Writes the low `n` bits of `value`, most significant first. `n` must be at most 64.
    pub fn write_bits(&mut self, value: u64, n: u32) {
        let mut n = n.min(64);
        while n > 0 {
            if self.used == 0 {
                self.buf.push(0);
            }
            let free = 8 - u32::from(self.used);
            let take = free.min(n);
            let shift = n - take;
            let bits = ((value >> shift) & ((1u64 << take) - 1)) as u8;
            if let Some(last) = self.buf.last_mut() {
                *last |= bits << (free - take);
            }
            self.used = ((u32::from(self.used) + take) % 8) as u8;
            n -= take;
        }
    }

    /// The bytes written so far. A partly used last byte is zero-padded.
    pub fn bytes(&self) -> &[u8] {
        &self.buf
    }

    /// Number of bits written.
    pub fn bit_len(&self) -> usize {
        match self.used {
            0 => self.buf.len() * 8,
            u => (self.buf.len() - 1) * 8 + usize::from(u),
        }
    }

    /// Consumes the writer, returning its bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

/// Reads bits from a byte slice. Every read is bounds checked.
#[derive(Debug, Clone)]
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    /// Starts reading at the first bit of `data`.
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Bits not yet consumed.
    pub fn remaining(&self) -> usize {
        self.data.len().saturating_mul(8).saturating_sub(self.pos)
    }

    /// Reads one bit.
    pub fn read_bit(&mut self) -> Result<bool> {
        Ok(self.read_bits(1)? == 1)
    }

    /// Reads `n` bits (at most 64) as the low bits of the result.
    pub fn read_bits(&mut self, n: u32) -> Result<u64> {
        if n > 64 || (n as usize) > self.remaining() {
            return Err(Error::corrupt("bit stream ended early"));
        }
        let mut out = 0u64;
        let mut left = n;
        while left > 0 {
            let byte = *self
                .data
                .get(self.pos / 8)
                .ok_or_else(|| Error::corrupt("bit stream ended early"))?;
            let in_byte = (self.pos % 8) as u32;
            let avail = 8 - in_byte;
            let take = avail.min(left);
            let bits = (u32::from(byte) >> (avail - take)) & ((1u32 << take) - 1);
            out = (out << take) | u64::from(bits);
            self.pos += take as usize;
            left -= take;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn write_then_read(fields in proptest::collection::vec((any::<u64>(), 0u32..=64), 0..64)) {
            let mut w = BitWriter::new();
            for (v, n) in &fields {
                w.write_bits(*v, *n);
            }
            let total: usize = fields.iter().map(|(_, n)| *n as usize).sum();
            prop_assert_eq!(w.bit_len(), total);
            let mut r = BitReader::new(w.bytes());
            for (v, n) in &fields {
                let mask = if *n == 64 { u64::MAX } else { (1u64 << n) - 1 };
                prop_assert_eq!(r.read_bits(*n).unwrap(), v & mask);
            }
        }
    }

    #[test]
    fn reading_past_the_end_fails() {
        let mut r = BitReader::new(&[0xff]);
        assert!(r.read_bits(9).is_err());
        assert_eq!(r.read_bits(8).unwrap(), 0xff);
        assert!(r.read_bit().is_err());
    }
}
