//! cepheid: a metrics database you can listen to.
#![forbid(unsafe_code)]

pub mod block;
pub mod bytes;
pub mod codec;
pub mod db;
pub mod error;
pub mod http;
pub mod index;
pub mod model;
pub mod query;
pub mod textfmt;
pub mod wal;

pub use error::{Error, Result};
