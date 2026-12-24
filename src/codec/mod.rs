//! Compression of sample streams.

pub mod bits;
pub mod chunk;

pub use chunk::{Decoder, Encoder, MAX_CHUNK_SAMPLES, decode_all};
