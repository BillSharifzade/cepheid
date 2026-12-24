//! Reading and writing 16-bit PCM WAV files.

use std::io::Write;

use crate::error::{Error, Result};

/// Writes interleaved 16-bit samples as a canonical WAV file.
pub fn write<W: Write>(mut out: W, rate: u32, channels: u16, samples: &[i16]) -> Result<()> {
    let data_len = samples
        .len()
        .checked_mul(2)
        .and_then(|n| u32::try_from(n).ok());
    let data_len = data_len
        .filter(|n| *n <= u32::MAX - 36)
        .ok_or_else(|| Error::limit("audio is too long for a WAV file"))?;
    let block = channels * 2;
    out.write_all(b"RIFF")?;
    out.write_all(&(36 + data_len).to_le_bytes())?;
    out.write_all(b"WAVEfmt ")?;
    out.write_all(&16u32.to_le_bytes())?;
    out.write_all(&1u16.to_le_bytes())?;
    out.write_all(&channels.to_le_bytes())?;
    out.write_all(&rate.to_le_bytes())?;
    out.write_all(&(rate * u32::from(block)).to_le_bytes())?;
    out.write_all(&block.to_le_bytes())?;
    out.write_all(&16u16.to_le_bytes())?;
    out.write_all(b"data")?;
    out.write_all(&data_len.to_le_bytes())?;
    let mut buf = Vec::with_capacity(samples.len().min(1 << 16) * 2);
    for chunk in samples.chunks(1 << 16) {
        buf.clear();
        buf.extend(chunk.iter().flat_map(|s| s.to_le_bytes()));
        out.write_all(&buf)?;
    }
    Ok(())
}

/// A decoded WAV file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wav {
    /// Samples per second.
    pub rate: u32,
    /// Channel count.
    pub channels: u16,
    /// Interleaved samples.
    pub samples: Vec<i16>,
}

/// Parses a 16-bit PCM WAV file written by [`write`] or any equivalent.
pub fn read(bytes: &[u8]) -> Result<Wav> {
    let bad = || Error::corrupt("not a 16-bit PCM WAV file");
    if bytes.get(0..4) != Some(b"RIFF") || bytes.get(8..12) != Some(b"WAVE") {
        return Err(bad());
    }
    let mut pos = 12;
    let (mut rate, mut channels) = (0u32, 0u16);
    while let Some(head) = bytes.get(pos..pos + 8) {
        let id = head.get(..4).ok_or_else(bad)?;
        let len = u32::from_le_bytes(
            head.get(4..8)
                .and_then(|b| b.try_into().ok())
                .ok_or_else(bad)?,
        ) as usize;
        let body = bytes.get(pos + 8..pos + 8 + len).ok_or_else(bad)?;
        match id {
            b"fmt " => {
                let get16 = |i: usize| {
                    body.get(i..i + 2)
                        .and_then(|b| b.try_into().ok())
                        .map(u16::from_le_bytes)
                };
                if get16(0) != Some(1) || get16(14) != Some(16) {
                    return Err(bad());
                }
                channels = get16(2).ok_or_else(bad)?;
                rate = body
                    .get(4..8)
                    .and_then(|b| b.try_into().ok())
                    .map(u32::from_le_bytes)
                    .ok_or_else(bad)?;
            }
            b"data" => {
                if channels == 0 || rate == 0 {
                    return Err(bad());
                }
                let samples = body
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b))
                    .collect();
                return Ok(Wav {
                    rate,
                    channels,
                    samples,
                });
            }
            _ => {}
        }
        pos += 8 + len + (len & 1);
    }
    Err(bad())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn write_then_read(samples in proptest::collection::vec(any::<i16>(), 0..500), stereo in any::<bool>()) {
            let ch = if stereo { 2 } else { 1 };
            let samples: Vec<i16> = samples.iter().copied().take(samples.len() / ch * ch).collect();
            let mut out = Vec::new();
            write(&mut out, 22_050, ch as u16, &samples).unwrap();
            prop_assert_eq!(out.len(), 44 + samples.len() * 2);
            prop_assert_eq!(read(&out).unwrap(), Wav { rate: 22_050, channels: ch as u16, samples });
        }

        #[test]
        fn garbage_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..200)) {
            let _ = read(&bytes);
        }
    }

    #[test]
    fn truncated_files_are_rejected() {
        let mut out = Vec::new();
        write(&mut out, 8000, 1, &[1, 2, 3]).unwrap();
        for cut in 0..out.len() {
            assert!(read(&out[..cut]).is_err(), "cut at {cut}");
        }
    }
}
