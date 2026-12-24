//! cepheid: a metrics database you can listen to.
#![forbid(unsafe_code)]

pub mod bytes;
pub mod codec;
pub mod error;

pub use error::{Error, Result};
