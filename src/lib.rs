//! cepheid: a metrics database you can listen to.
#![forbid(unsafe_code)]

pub mod api;
pub mod block;
pub mod bytes;
pub mod codec;
pub mod config;
pub mod crash;
pub mod db;
pub mod demo;
pub mod error;
pub mod http;
pub mod index;
pub mod model;
pub mod music;
pub mod query;
pub mod scrape;
pub mod textfmt;
pub mod wal;

pub use error::{Error, Result};
