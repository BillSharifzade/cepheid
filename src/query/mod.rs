//! The query language: selectors, `rate`, aggregation, arithmetic and `histogram_quantile`.

mod eval;
mod parse;

pub use eval::{Series, bucket_quantile, counter_increase, query_instant, query_range};
pub use parse::{
    AggOp, BinOp, Expr, MAX_DEPTH, MAX_QUERY_LEN, RangeFn, Selector, parse, parse_duration,
};
