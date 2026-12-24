//! Checks the query engine against a slow, direct implementation on generated data.
//!
//! The reference below evaluates each query shape with plain loops over the raw samples. It
//! shares no code with the engine. Data is ingested in batches with block flushes and a
//! restart in between, so the engine reads from blocks, replayed log and head.

use std::collections::BTreeMap;

use cepheid::db::{Db, Options, Row};
use cepheid::model::Labels;
use cepheid::query::{self, Series};
use proptest::prelude::*;

const T0: i64 = 1_700_000_000_000;
const LOOKBACK: i64 = 300_000;

type Raw = Vec<(Labels, Vec<(i64, f64)>)>;

fn labels(pairs: &[(&str, String)]) -> Labels {
    Labels::from_pairs(pairs.iter().map(|(k, v)| (*k, v.as_str())))
}

/// A counter series: integer increments with occasional resets, irregular timestamps.
fn counter_series() -> impl Strategy<Value = Vec<(i64, f64)>> {
    proptest::collection::vec((1_000i64..30_000, 0u32..50, 0u32..10, 0u32..20), 2..60).prop_map(
        |steps| {
            let (mut t, mut v) = (T0, 100.0f64);
            let mut out = vec![(t, v)];
            for (dt, inc, reset, to) in steps {
                t += dt;
                v = if reset == 0 {
                    f64::from(to)
                } else {
                    v + f64::from(inc)
                };
                out.push((t, v));
            }
            out
        },
    )
}

fn counters() -> impl Strategy<Value = Raw> {
    proptest::collection::vec(counter_series(), 1..5).prop_map(|all| {
        all.into_iter()
            .enumerate()
            .map(|(i, s)| {
                let g = if i % 2 == 0 { "a" } else { "b" };
                (
                    labels(&[
                        ("__name__", "c".into()),
                        ("g", g.into()),
                        ("n", i.to_string()),
                    ]),
                    s,
                )
            })
            .collect()
    })
}

const LES: [&str; 4] = ["0.1", "0.5", "1", "+Inf"];

/// Cumulative histogram buckets for two jobs scraped at the same times.
fn histograms() -> impl Strategy<Value = Raw> {
    proptest::collection::vec(
        (1_000i64..20_000, proptest::collection::vec(0u32..30, 8)),
        2..40,
    )
    .prop_map(|steps| {
        let mut t = T0;
        let mut cum = [[0f64; 4]; 2];
        let mut data: Vec<Vec<(i64, f64)>> = vec![Vec::new(); 8];
        for (dt, obs) in steps {
            t += dt;
            for job in 0..2 {
                for b in 0..4 {
                    cum[job][b] += f64::from(obs.get(job * 4 + b).copied().unwrap_or(0));
                }
                let mut acc = 0.0;
                for b in 0..4 {
                    acc += cum[job][b];
                    data[job * 4 + b].push((t, acc));
                }
            }
        }
        data.into_iter()
            .enumerate()
            .map(|(i, s)| {
                let (job, b) = (i / 4, i % 4);
                let l = labels(&[
                    ("__name__", "hb".into()),
                    ("job", format!("j{job}")),
                    ("le", LES[b].into()),
                ]);
                (l, s)
            })
            .collect()
    })
}

fn ingest(db_dir: &std::path::Path, raw: &Raw, restart_at: usize) -> Db {
    let mut rows: Vec<(i64, usize)> = Vec::new();
    for (si, (_, s)) in raw.iter().enumerate() {
        rows.extend(s.iter().map(|(t, _)| (*t, si)));
    }
    rows.sort();
    let mut cursor = vec![0usize; raw.len()];
    let mut db = Db::open(db_dir, Options::default()).unwrap();
    for (n, batch) in rows.chunks(7).enumerate() {
        let rows: Vec<Row> = batch
            .iter()
            .map(|(_, si)| {
                let (l, s) = &raw[*si];
                let (t, v) = s[cursor[*si]];
                cursor[*si] += 1;
                Row {
                    labels: l.clone(),
                    t,
                    v,
                }
            })
            .collect();
        let rep = db.append(&rows).unwrap();
        assert_eq!(rep.accepted as usize, rows.len());
        if n % 5 == 4 {
            db.flush().unwrap();
        }
        if n == restart_at {
            drop(db);
            db = Db::open(db_dir, Options::default()).unwrap();
        }
    }
    db
}

// ---- the reference ----

fn ref_instant(s: &[(i64, f64)], t: i64) -> Option<f64> {
    let mut best = None;
    for (st, v) in s {
        if *st <= t && *st > t - LOOKBACK {
            best = Some(*v);
        }
    }
    best
}

fn ref_increase_rate(s: &[(i64, f64)], t: i64, w: i64, rate: bool) -> Option<f64> {
    let win: Vec<_> = s.iter().filter(|(st, _)| *st > t - w && *st <= t).collect();
    if win.len() < 2 {
        return None;
    }
    let mut inc = 0.0;
    for i in 1..win.len() {
        inc += if win[i].1 < win[i - 1].1 {
            win[i].1
        } else {
            win[i].1 - win[i - 1].1
        };
    }
    Some(if rate {
        inc / ((win[win.len() - 1].0 - win[0].0) as f64 / 1000.0)
    } else {
        inc
    })
}

fn ref_quantile(q: f64, mut b: Vec<(f64, f64)>) -> Option<f64> {
    b.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap());
    if b.len() < 2 || !b[b.len() - 1].0.is_infinite() {
        return None;
    }
    let total = b[b.len() - 1].1;
    if total == 0.0 {
        return None;
    }
    let rank = q * total;
    for i in 0..b.len() {
        if b[i].1 >= rank {
            if i == b.len() - 1 {
                return Some(b[i - 1].0);
            }
            let lo_bound = if i == 0 { 0.0 } else { b[i - 1].0 };
            let lo_count = if i == 0 { 0.0 } else { b[i - 1].1 };
            if b[i].1 == lo_count {
                return None;
            }
            return Some(lo_bound + (b[i].0 - lo_bound) * (rank - lo_count) / (b[i].1 - lo_count));
        }
    }
    None
}

fn grid(start: i64, end: i64, step: i64) -> Vec<i64> {
    (0..)
        .map(|i| start + i * step)
        .take_while(|t| *t <= end)
        .collect()
}

type Expected = BTreeMap<String, Vec<(i64, f64)>>;

fn per_series(
    raw: &Raw,
    name: &str,
    ts: &[i64],
    f: impl Fn(&[(i64, f64)], i64) -> Option<f64>,
) -> Vec<(Labels, Vec<(i64, f64)>)> {
    raw.iter()
        .filter(|(l, _)| l.metric_name() == name)
        .map(|(l, s)| {
            (
                l.clone(),
                ts.iter()
                    .filter_map(|t| f(s, *t).map(|v| (*t, v)))
                    .collect(),
            )
        })
        .collect()
}

fn sum_by(series: Vec<(Labels, Vec<(i64, f64)>)>, by: &[&str]) -> Expected {
    let mut groups: BTreeMap<String, BTreeMap<i64, f64>> = BTreeMap::new();
    for (l, pts) in series {
        let key =
            Labels::from_pairs(by.iter().filter_map(|b| l.get(b).map(|v| (*b, v)))).to_string();
        let g = groups.entry(key).or_default();
        for (t, v) in pts {
            *g.entry(t).or_insert(0.0) += v;
        }
    }
    groups
        .into_iter()
        .map(|(k, g)| (k, g.into_iter().collect()))
        .collect()
}

fn as_map(series: Vec<Series>) -> Expected {
    series
        .into_iter()
        .map(|s| (s.labels.to_string(), s.points))
        .collect()
}

fn close(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0)
}

fn assert_same(got: &Expected, want: &Expected, q: &str) {
    let want: Expected = want
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        want.keys().collect::<Vec<_>>(),
        "series differ for {q}"
    );
    for (k, w) in &want {
        let g = &got[k];
        assert_eq!(
            g.len(),
            w.len(),
            "point count differs for {q} {k}\n got {g:?}\nwant {w:?}"
        );
        for (x, y) in g.iter().zip(w) {
            assert_eq!(x.0, y.0, "timestamps differ for {q} {k}");
            assert!(
                close(x.1, y.1),
                "{q} {k} at {}: got {} want {}",
                x.0,
                x.1,
                y.1
            );
        }
    }
}

fn run(db: &Db, q: &str, start: i64, end: i64, step: i64) -> Expected {
    as_map(query::query_range(db, &query::parse(q).unwrap(), start, end, step).unwrap())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 40, .. ProptestConfig::default() })]

    #[test]
    fn counter_queries_match_the_reference(
        raw in counters(),
        restart_at in 0usize..30,
        window_s in 5i64..120,
        step_s in 1i64..40,
        offset in 0i64..60_000,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db = ingest(dir.path(), &raw, restart_at);
        let w = window_s * 1000;
        let last = raw.iter().map(|(_, s)| s[s.len() - 1].0).max().unwrap();
        let (start, end, step) = (T0 + offset % (last - T0 + 1), last + 10_000, step_s * 1000);
        let ts = grid(start, end, step);

        let q = format!("rate(c[{window_s}s])");
        let want = per_series(&raw, "c", &ts, |s, t| ref_increase_rate(s, t, w, true));
        let want: Expected = want.into_iter().map(|(l, p)| (l.without("__name__").to_string(), p)).collect();
        assert_same(&run(&db, &q, start, end, step), &want, &q);

        let q = format!("increase(c[{window_s}s])");
        let want = per_series(&raw, "c", &ts, |s, t| ref_increase_rate(s, t, w, false));
        let want: Expected = want.into_iter().map(|(l, p)| (l.without("__name__").to_string(), p)).collect();
        assert_same(&run(&db, &q, start, end, step), &want, &q);

        let q = format!("sum by (g) (rate(c[{window_s}s]))");
        let want = sum_by(per_series(&raw, "c", &ts, |s, t| ref_increase_rate(s, t, w, true)), &["g"]);
        assert_same(&run(&db, &q, start, end, step), &want, &q);

        let q = "sum(c)";
        let want = sum_by(per_series(&raw, "c", &ts, |s, t| ref_instant(s, t)), &[]);
        assert_same(&run(&db, q, start, end, step), &want, q);

        let q = format!("sum(increase(c[{window_s}s])) / 2");
        let want: Expected = sum_by(per_series(&raw, "c", &ts, |s, t| ref_increase_rate(s, t, w, false)), &[])
            .into_iter()
            .map(|(k, p)| (k, p.into_iter().map(|(t, v)| (t, v / 2.0)).collect()))
            .collect();
        assert_same(&run(&db, &q, start, end, step), &want, &q);
    }

    #[test]
    fn histogram_quantiles_match_the_reference(
        raw in histograms(),
        restart_at in 0usize..30,
        qi in 0usize..5,
        window_s in 20i64..200,
    ) {
        let qv = [0.0, 0.5, 0.9, 0.99, 1.0][qi];
        let dir = tempfile::tempdir().unwrap();
        let db = ingest(dir.path(), &raw, restart_at);
        let last = raw.iter().map(|(_, s)| s[s.len() - 1].0).max().unwrap();
        let (start, end, step) = (T0, last + 5_000, 15_000);
        let ts = grid(start, end, step);
        let w = window_s * 1000;

        let q = format!("histogram_quantile({qv}, sum by (le) (rate(hb[{window_s}s])))");
        // Per bucket bound: sum of the rates of both jobs, then the quantile per step.
        let rates = per_series(&raw, "hb", &ts, |s, t| ref_increase_rate(s, t, w, true));
        let mut want_pts = Vec::new();
        for t in &ts {
            let mut by_le: BTreeMap<usize, f64> = BTreeMap::new();
            for (l, pts) in &rates {
                if let Some((_, v)) = pts.iter().find(|p| p.0 == *t) {
                    let b = LES.iter().position(|x| Some(*x) == l.get("le")).unwrap();
                    *by_le.entry(b).or_insert(0.0) += v;
                }
            }
            let buckets: Vec<(f64, f64)> = by_le
                .into_iter()
                .map(|(b, v)| (if b == 3 { f64::INFINITY } else { LES[b].parse().unwrap() }, v))
                .collect();
            if let Some(v) = ref_quantile(qv, buckets) {
                want_pts.push((*t, v));
            }
        }
        let want: Expected = [("".to_owned(), want_pts)].into_iter().collect();
        assert_same(&run(&db, &q, start, end, 15_000), &want, &q);
    }
}
