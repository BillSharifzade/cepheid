//! cepheid: a metrics database you can listen to.
#![forbid(unsafe_code)]

pub mod bytes;
pub mod codec;
pub mod error;
pub mod index;
pub mod model;
pub mod wal;

pub use error::{Error, Result};
