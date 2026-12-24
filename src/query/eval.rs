//! Evaluation of parsed queries against the database.
//!
//! Every query runs on a grid of evaluation times `start, start+step, ...`. Each node of the
//! expression produces, per series, a sparse list of `(grid index, value)` points. Memory is
//! bounded by a budget that counts decoded samples and produced points.

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use super::parse::{AggOp, BinOp, Expr, RangeFn, Selector};
use crate::db::Db;
use crate::error::{Error, Result};
use crate::model::{Labels, NAME_LABEL, Ts};

/// One result series.
#[derive(Debug, Clone, PartialEq)]
pub struct Series {
    /// Labels of the series.
    pub labels: Labels,
    /// `(timestamp, value)` in time order.
    pub points: Vec<(Ts, f64)>,
}

#[derive(Debug, Clone)]
struct Out {
    labels: Labels,
    pts: Vec<(u32, f64)>,
}

#[derive(Debug)]
enum Val {
    Scalar(f64),
    Vector(Vec<Out>),
}

/// A series with its samples, ready to evaluate.
type Loaded = (Labels, Vec<(Ts, f64)>);
/// One histogram bucket: its upper bound and its points.
type Bucket = (f64, Vec<(u32, f64)>);

struct Ctx<'a> {
    db: &'a Db,
    start: Ts,
    step: Ts,
    n: u32,
    deadline: Instant,
    budget: usize,
}

/// Evaluates `expr` at every `step` milliseconds from `start` to `end` inclusive.
pub fn query_range(db: &Db, expr: &Expr, start: Ts, end: Ts, step: Ts) -> Result<Vec<Series>> {
    let limits = &db.options().query;
    if step <= 0 {
        return Err(Error::query("step must be positive"));
    }
    if end < start {
        return Err(Error::query("end is before start"));
    }
    let steps = (i128::from(end) - i128::from(start)) / i128::from(step) + 1;
    if steps > limits.max_steps as i128 {
        return Err(Error::limit(format!(
            "{steps} steps requested, the limit is {}",
            limits.max_steps
        )));
    }
    let mut cx = Ctx {
        db,
        start,
        step,
        n: steps as u32,
        deadline: Instant::now() + limits.timeout,
        budget: limits.max_samples,
    };
    let val = cx.eval(expr)?;
    let outs = match val {
        Val::Vector(v) => v,
        Val::Scalar(x) => vec![Out {
            labels: Labels::default(),
            pts: (0..cx.n).map(|i| (i, x)).collect(),
        }],
    };
    let mut series: Vec<Series> = outs
        .into_iter()
        .filter(|o| !o.pts.is_empty())
        .map(|o| Series {
            points: o.pts.iter().map(|(i, v)| (cx.time(*i), *v)).collect(),
            labels: o.labels,
        })
        .collect();
    series.sort_by(|a, b| a.labels.cmp(&b.labels));
    Ok(series)
}

/// Evaluates `expr` at a single time.
pub fn query_instant(db: &Db, expr: &Expr, t: Ts) -> Result<Vec<Series>> {
    query_range(db, expr, t, t, 1)
}

impl Ctx<'_> {
    fn time(&self, i: u32) -> Ts {
        self.start
            .saturating_add(self.step.saturating_mul(Ts::from(i)))
    }

    fn end(&self) -> Ts {
        self.time(self.n - 1)
    }

    fn spend(&mut self, n: usize) -> Result<()> {
        self.budget = self
            .budget
            .checked_sub(n)
            .ok_or_else(|| Error::limit("query touches too many samples"))?;
        if Instant::now() > self.deadline {
            return Err(Error::limit("query ran out of time"));
        }
        Ok(())
    }

    fn eval(&mut self, e: &Expr) -> Result<Val> {
        match e {
            Expr::Number(v) => Ok(Val::Scalar(*v)),
            Expr::Selector(s) => self.instant(s),
            Expr::Range {
                func,
                selector,
                range_ms,
            } => self.range(*func, selector, *range_ms),
            Expr::Aggregate { op, by, expr } => {
                let v = self.eval(expr)?;
                self.aggregate(*op, by, v)
            }
            Expr::Quantile { q, expr } => {
                let v = self.eval(expr)?;
                self.quantile(*q, v)
            }
            Expr::Binary { op, lhs, rhs } => {
                let (l, r) = (self.eval(lhs)?, self.eval(rhs)?);
                self.binary(*op, l, r)
            }
        }
    }

    /// Loads every series of a selector with its samples in `[start - back, end]`.
    fn load(&mut self, sel: &Selector, back: Ts) -> Result<Vec<Loaded>> {
        let (min_t, max_t) = (self.start.saturating_sub(back), self.end());
        let chunks = self.db.select(&sel.matchers, min_t, max_t)?;
        let mut out = Vec::with_capacity(chunks.len());
        for sc in chunks {
            let samples = sc.samples(min_t, max_t)?;
            self.spend(samples.len() + 1)?;
            let pts: Vec<(Ts, f64)> = samples
                .iter()
                .filter(|s| !s.v.is_nan())
                .map(|s| (s.t, s.v))
                .collect();
            if !pts.is_empty() {
                out.push((sc.labels, pts));
            }
        }
        Ok(out)
    }

    fn instant(&mut self, sel: &Selector) -> Result<Val> {
        let lookback = self.db.options().query.lookback_ms;
        let mut outs = Vec::new();
        for (labels, samples) in self.load(sel, lookback)? {
            let mut pts = Vec::new();
            let mut j = 0;
            for i in 0..self.n {
                let t = self.time(i);
                while samples.get(j).is_some_and(|s| s.0 <= t) {
                    j += 1;
                }
                if let Some((st, v)) = j.checked_sub(1).and_then(|k| samples.get(k))
                    && *st > t.saturating_sub(lookback)
                {
                    pts.push((i, *v));
                }
            }
            self.spend(pts.len())?;
            outs.push(Out { labels, pts });
        }
        Ok(Val::Vector(outs))
    }

    fn range(&mut self, func: RangeFn, sel: &Selector, range_ms: Ts) -> Result<Val> {
        let mut outs = Vec::new();
        for (labels, samples) in self.load(sel, range_ms)? {
            let (mut lo, mut hi) = (0usize, 0usize);
            let mut pts = Vec::new();
            for i in 0..self.n {
                let t = self.time(i);
                while samples.get(hi).is_some_and(|s| s.0 <= t) {
                    hi += 1;
                }
                let floor = t.saturating_sub(range_ms);
                while lo < hi && samples.get(lo).is_some_and(|s| s.0 <= floor) {
                    lo += 1;
                }
                let window = samples.get(lo..hi).unwrap_or_default();
                self.spend(window.len())?;
                if let (Some(first), Some(last)) = (window.first(), window.last())
                    && window.len() >= 2
                {
                    let inc = counter_increase(window);
                    let v = match func {
                        RangeFn::Increase => inc,
                        RangeFn::Rate => inc / ((last.0 - first.0) as f64 / 1000.0),
                    };
                    pts.push((i, v));
                }
            }
            outs.push(Out {
                labels: labels.without(NAME_LABEL),
                pts,
            });
        }
        Ok(Val::Vector(outs))
    }

    fn aggregate(&mut self, op: AggOp, by: &[String], v: Val) -> Result<Val> {
        let outs = match v {
            Val::Vector(v) => v,
            Val::Scalar(_) => return Err(Error::query("cannot aggregate a number")),
        };
        let mut groups: BTreeMap<Labels, Vec<(u32, f64)>> = BTreeMap::new();
        for o in outs {
            groups.entry(o.labels.only(by)).or_default().extend(o.pts);
        }
        let mut result = Vec::with_capacity(groups.len());
        for (labels, mut all) in groups {
            self.spend(all.len())?;
            all.sort_by_key(|p| p.0);
            let pts = runs(&all)
                .map(|(i, run)| {
                    let vals = run.iter().map(|p| p.1);
                    let v = match op {
                        AggOp::Sum => vals.sum(),
                        AggOp::Avg => vals.sum::<f64>() / run.len() as f64,
                        AggOp::Min => vals.fold(f64::INFINITY, f64::min),
                        AggOp::Max => vals.fold(f64::NEG_INFINITY, f64::max),
                        AggOp::Count => run.len() as f64,
                    };
                    (i, v)
                })
                .collect();
            result.push(Out { labels, pts });
        }
        Ok(Val::Vector(result))
    }

    fn quantile(&mut self, q: f64, v: Val) -> Result<Val> {
        let outs = match v {
            Val::Vector(v) => v,
            Val::Scalar(_) => return Err(Error::query("histogram_quantile needs buckets")),
        };
        let mut groups: BTreeMap<Labels, Vec<Bucket>> = BTreeMap::new();
        for o in outs {
            let Some(le) = o.labels.get("le").and_then(parse_le) else {
                continue;
            };
            groups
                .entry(o.labels.without("le").without(NAME_LABEL))
                .or_default()
                .push((le, o.pts));
        }
        let mut result = Vec::new();
        for (labels, mut buckets) in groups {
            buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut all: Vec<(u32, (f64, f64))> = Vec::new();
            for (le, pts) in &buckets {
                all.extend(pts.iter().map(|(i, v)| (*i, (*le, *v))));
            }
            self.spend(all.len())?;
            all.sort_by_key(|p| p.0);
            let pts = runs(&all)
                .filter_map(|(i, run)| {
                    let b: Vec<(f64, f64)> = run.iter().map(|p| p.1).collect();
                    bucket_quantile(q, &b).map(|v| (i, v))
                })
                .collect();
            result.push(Out { labels, pts });
        }
        Ok(Val::Vector(result))
    }

    fn binary(&mut self, op: BinOp, l: Val, r: Val) -> Result<Val> {
        match (l, r) {
            (Val::Scalar(a), Val::Scalar(b)) => Ok(Val::Scalar(arith(op, a, b))),
            (Val::Vector(v), Val::Scalar(s)) => self.map_vector(v, |x| arith(op, x, s)),
            (Val::Scalar(s), Val::Vector(v)) => self.map_vector(v, |x| arith(op, s, x)),
            (Val::Vector(a), Val::Vector(b)) => {
                let mut right: HashMap<Labels, Out> = HashMap::with_capacity(b.len());
                for o in b {
                    let key = o.labels.without(NAME_LABEL);
                    if right.insert(key, o).is_some() {
                        return Err(Error::query("many-to-many matching is not supported"));
                    }
                }
                let mut seen: HashMap<Labels, ()> = HashMap::new();
                let mut result = Vec::new();
                for o in a {
                    let key = o.labels.without(NAME_LABEL);
                    if seen.insert(key.clone(), ()).is_some() {
                        return Err(Error::query("many-to-many matching is not supported"));
                    }
                    let Some(m) = right.get(&key) else { continue };
                    let pts = join(&o.pts, &m.pts, |x, y| arith(op, x, y));
                    self.spend(pts.len())?;
                    result.push(Out { labels: key, pts });
                }
                Ok(Val::Vector(result))
            }
        }
    }

    fn map_vector(&mut self, v: Vec<Out>, f: impl Fn(f64) -> f64) -> Result<Val> {
        let mut out = Vec::with_capacity(v.len());
        for o in v {
            self.spend(o.pts.len())?;
            out.push(Out {
                labels: o.labels.without(NAME_LABEL),
                pts: o.pts.into_iter().map(|(i, x)| (i, f(x))).collect(),
            });
        }
        Ok(Val::Vector(out))
    }
}

fn arith(op: BinOp, a: f64, b: f64) -> f64 {
    match op {
        BinOp::Add => a + b,
        BinOp::Sub => a - b,
        BinOp::Mul => a * b,
        BinOp::Div => a / b,
    }
}

fn parse_le(s: &str) -> Option<f64> {
    match s {
        "+Inf" | "Inf" | "inf" | "+inf" => Some(f64::INFINITY),
        _ => s.parse().ok().filter(|v: &f64| !v.is_nan()),
    }
}

/// Groups consecutive items with the same grid index.
fn runs<T>(sorted: &[(u32, T)]) -> impl Iterator<Item = (u32, &[(u32, T)])> {
    let mut rest = sorted;
    std::iter::from_fn(move || {
        let first = rest.first()?.0;
        let n = rest.iter().take_while(|p| p.0 == first).count();
        let (run, tail) = rest.split_at(n);
        rest = tail;
        Some((first, run))
    })
}

/// Merge-joins two index-sorted point lists on equal indices.
fn join(a: &[(u32, f64)], b: &[(u32, f64)], f: impl Fn(f64, f64) -> f64) -> Vec<(u32, f64)> {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while let (Some(x), Some(y)) = (a.get(i), b.get(j)) {
        match x.0.cmp(&y.0) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push((x.0, f(x.1, y.1)));
                i += 1;
                j += 1;
            }
        }
    }
    out
}

/// Sum of the increases between consecutive samples. A decrease is a counter reset, and the
/// new value counts as the increase since zero.
pub fn counter_increase(window: &[(Ts, f64)]) -> f64 {
    window
        .windows(2)
        .map(|w| match (w.first(), w.get(1)) {
            (Some(a), Some(b)) if b.1 >= a.1 => b.1 - a.1,
            (_, Some(b)) => b.1,
            _ => 0.0,
        })
        .sum()
}

/// The `q`-quantile of cumulative histogram buckets `(upper bound, count)`, sorted by bound.
/// Follows the usual linear interpolation inside the bucket. `None` when the buckets cannot
/// answer: no `+Inf` bucket, fewer than two buckets, or no observations.
pub fn bucket_quantile(q: f64, buckets: &[(f64, f64)]) -> Option<f64> {
    if q.is_nan() {
        return None;
    }
    // Coalesce equal bounds, then make the counts monotonic.
    let mut b: Vec<(f64, f64)> = Vec::with_capacity(buckets.len());
    for (le, c) in buckets {
        match b.last_mut() {
            Some(last) if last.0 == *le => last.1 += c,
            _ => b.push((*le, *c)),
        }
    }
    if b.len() < 2 || b.last().map(|x| x.0) != Some(f64::INFINITY) {
        return None;
    }
    let mut top = f64::NEG_INFINITY;
    for x in &mut b {
        top = top.max(x.1);
        x.1 = top;
    }
    if q < 0.0 {
        return Some(f64::NEG_INFINITY);
    }
    if q > 1.0 {
        return Some(f64::INFINITY);
    }
    let total = b.last()?.1;
    if total <= 0.0 {
        return None;
    }
    let rank = q * total;
    let i = b.iter().position(|x| x.1 >= rank)?;
    if i == b.len() - 1 {
        return Some(b.get(b.len() - 2)?.0);
    }
    let (upper, count) = *b.get(i)?;
    if i == 0 && upper <= 0.0 {
        return Some(upper);
    }
    let (lower, below) = if i == 0 { (0.0, 0.0) } else { *b.get(i - 1)? };
    let in_bucket = count - below;
    if in_bucket <= 0.0 {
        return None;
    }
    Some(lower + (upper - lower) * ((rank - below) / in_bucket))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Options, Row};
    use crate::query::parse::parse;

    type TestRow<'a> = (&'a [(&'a str, &'a str)], i64, f64);

    fn db_with(rows: &[TestRow<'_>]) -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), Options::default()).unwrap();
        let rows: Vec<Row> = rows
            .iter()
            .map(|(l, t, v)| Row {
                labels: Labels::from_pairs(l.iter().copied()),
                t: *t,
                v: *v,
            })
            .collect();
        db.append(&rows).unwrap();
        (dir, db)
    }

    fn run(db: &Db, q: &str, start: i64, end: i64, step: i64) -> Vec<(String, Vec<(i64, f64)>)> {
        query_range(db, &parse(q).unwrap(), start, end, step)
            .unwrap()
            .into_iter()
            .map(|s| (s.labels.to_string(), s.points))
            .collect()
    }

    #[test]
    fn instant_selector_uses_the_latest_sample_within_the_lookback() {
        let (_d, db) = db_with(&[
            (&[("__name__", "g")], 1000, 5.0),
            (&[("__name__", "g")], 2000, 7.0),
        ]);
        let got = run(&db, "g", 500, 3000, 500);
        assert_eq!(
            got[0].1,
            [
                (1000, 5.0),
                (1500, 5.0),
                (2000, 7.0),
                (2500, 7.0),
                (3000, 7.0)
            ]
        );
        // Nothing is returned once the newest sample is older than the lookback.
        assert!(run(&db, "g", 400_000, 400_000, 1).is_empty());
    }

    #[test]
    fn rate_handles_counter_resets_and_needs_two_samples() {
        let l: &[(&str, &str)] = &[("__name__", "c")];
        let (_d, db) = db_with(&[
            (l, 0, 0.0),
            (l, 10_000, 100.0),
            (l, 20_000, 30.0),
            (l, 30_000, 80.0),
        ]);
        // The window (0, 30000] holds the samples at 10000, 20000 and 30000: +30 after the
        // reset to 30, then +50. The step from 0 to 100 happens before the window opens.
        let got = run(&db, "increase(c[30s])", 30_000, 30_000, 1);
        assert_eq!(got[0].1, [(30_000, 30.0 + 50.0)]);
        let got = run(&db, "rate(c[31s])", 30_000, 30_000, 1);
        assert_eq!(got[0].1, [(30_000, (100.0 + 30.0 + 50.0) / 30.0)]);
        assert!(run(&db, "rate(c[5s])", 30_000, 30_000, 1).is_empty());
        assert_eq!(got[0].0, "");
    }

    #[test]
    fn aggregation_and_arithmetic() {
        let rows: Vec<TestRow<'_>> = vec![
            (&[("__name__", "m"), ("a", "x"), ("b", "1")], 1000, 1.0),
            (&[("__name__", "m"), ("a", "x"), ("b", "2")], 1000, 2.0),
            (&[("__name__", "m"), ("a", "y"), ("b", "1")], 1000, 10.0),
        ];
        let (_d, db) = db_with(&rows);
        let g = |q: &str| run(&db, q, 1000, 1000, 1);
        assert_eq!(g("sum(m)")[0].1, [(1000, 13.0)]);
        let by = g("sum by (a) (m)");
        assert_eq!((by[0].0.as_str(), by[0].1[0].1), (r#"{a="x"}"#, 3.0));
        assert_eq!((by[1].0.as_str(), by[1].1[0].1), (r#"{a="y"}"#, 10.0));
        assert_eq!(g("max(m)")[0].1[0].1, 10.0);
        assert_eq!(g("min(m)")[0].1[0].1, 1.0);
        assert_eq!(g("count(m)")[0].1[0].1, 3.0);
        assert_eq!(g("avg(m)")[0].1[0].1, 13.0 / 3.0);
        assert_eq!(g("sum(m) / count(m) * 3")[0].1[0].1, 13.0);
        assert_eq!(g("2 - sum(m)")[0].1[0].1, -11.0);
        assert_eq!(g("1 + 2 * 3")[0].1[0].1, 7.0);
        let ratio = g("m / m");
        assert_eq!(ratio.len(), 3);
        assert!(ratio.iter().all(|r| r.1[0].1 == 1.0));
    }

    #[test]
    fn many_to_many_matching_is_an_error() {
        let rows: Vec<TestRow<'_>> = vec![
            (&[("__name__", "m"), ("a", "x")], 1000, 1.0),
            (&[("__name__", "n"), ("a", "x")], 1000, 1.0),
            (&[("__name__", "m"), ("a", "y")], 1000, 1.0),
        ];
        let (_d, db) = db_with(&rows);
        let e = parse(r#"{__name__=~"m|n"} / m"#).unwrap();
        assert!(query_range(&db, &e, 1000, 1000, 1).is_err());
    }

    #[test]
    fn quantile_matches_hand_computed_values() {
        let b = [
            (0.1, 10.0),
            (0.5, 90.0),
            (1.0, 100.0),
            (f64::INFINITY, 100.0),
        ];
        assert_eq!(bucket_quantile(0.5, &b), Some(0.1 + 0.4 * (40.0 / 80.0)));
        assert_eq!(bucket_quantile(0.05, &b), Some(0.05));
        assert_eq!(bucket_quantile(1.0, &b), Some(1.0));
        assert_eq!(bucket_quantile(-1.0, &b), Some(f64::NEG_INFINITY));
        assert_eq!(bucket_quantile(2.0, &b), Some(f64::INFINITY));
        assert_eq!(bucket_quantile(0.5, &b[..3]), None);
        assert_eq!(
            bucket_quantile(0.5, &[(1.0, 0.0), (f64::INFINITY, 0.0)]),
            None
        );
        // Observations beyond the last finite bound report that bound.
        let b = [(1.0, 1.0), (f64::INFINITY, 10.0)];
        assert_eq!(bucket_quantile(0.9, &b), Some(1.0));
    }

    #[test]
    fn limits_stop_expensive_queries() {
        let (_d, db) = db_with(&[(&[("__name__", "g")], 1000, 5.0)]);
        let e = parse("g").unwrap();
        assert!(query_range(&db, &e, 0, 100_000_000, 1).is_err());
        assert!(query_range(&db, &e, 5, 1, 1).is_err());
        assert!(query_range(&db, &e, 0, 5, 0).is_err());
        assert!(query_range(&db, &e, i64::MIN, i64::MAX, i64::MAX).is_ok());
    }
}
