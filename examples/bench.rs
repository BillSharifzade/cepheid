//! Measures ingest rate, storage cost, query latency and memory per series.
//! Run through `scripts/bench.sh`, which prints the machine and the load next to the numbers.

use std::time::{Duration, Instant};

use cepheid::db::{Db, Options, Row};
use cepheid::demo::Sim;
use cepheid::model::Labels;
use cepheid::music::Rng;
use cepheid::query;
use cepheid::scrape;
use cepheid::wal::SyncMode;

const T0: i64 = 1_700_000_000_000;

fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                l.strip_prefix("VmRSS:")
                    .and_then(|v| v.split_whitespace().next()?.parse().ok())
            })
        })
        .unwrap_or(0)
}

fn open(dir: &std::path::Path, sync: SyncMode) -> cepheid::Result<Db> {
    let opts = Options {
        sync,
        block_span_ms: 3_600_000,
        ..Options::default()
    };
    Db::open(dir, opts)
}

/// Series of the synthetic set: half counters, half gauges, five labels each.
fn synthetic_labels(n: usize) -> Vec<Labels> {
    synthetic_labels_range(0..n)
}

fn synthetic_labels_range(range: std::ops::Range<usize>) -> Vec<Labels> {
    range
        .map(|i| {
            let name = if i % 2 == 0 {
                "bench_requests_total"
            } else {
                "bench_temperature"
            };
            Labels::from_pairs([
                ("__name__", name.to_owned()),
                ("job", format!("job{}", i % 20)),
                (
                    "instance",
                    format!("10.0.{}.{}:9100", i / 250 % 250, i % 250),
                ),
                ("zone", format!("zone{}", i % 7)),
                ("id", i.to_string()),
            ])
        })
        .collect()
}

/// Next values of the synthetic series: counters grow by 0 to 40, gauges walk by hundredths.
fn step_values(rng: &mut Rng, vals: &mut [f64]) {
    for (i, v) in vals.iter_mut().enumerate() {
        if i % 2 == 0 {
            *v += f64::from(rng.below(41));
        } else {
            *v = ((*v + (f64::from(rng.below(21)) - 10.0) / 100.0) * 100.0).round() / 100.0;
        }
    }
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted.get(i).map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

fn time_query(
    db: &Db,
    label: &str,
    q: &str,
    from: i64,
    to: i64,
    step: i64,
    reps: usize,
) -> cepheid::Result<()> {
    let expr = query::parse(q)?;
    let mut runs = Vec::new();
    let mut points = 0;
    for _ in 0..reps {
        let t = Instant::now();
        let r = query::query_range(db, &expr, from, to, step)?;
        runs.push(t.elapsed());
        points = r.iter().map(|s| s.points.len()).sum::<usize>();
    }
    runs.sort();
    println!(
        "| {label} | {points} | {:.2} | {:.2} |",
        percentile(&runs, 0.5),
        percentile(&runs, 0.99)
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let quick = std::env::args().any(|a| a == "--quick");
    let tmp = std::env::temp_dir().join(format!("cepheid-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);

    // ---- Data set A: the simulated service, two hours scraped every two seconds.
    let dir_a = tmp.join("a");
    let db = open(&dir_a, SyncMode::Never)?;
    let mut sim = Sim::new(T0, 1);
    let scrapes = if quick { 900 } else { 3600 };
    for k in 0..=scrapes {
        let t = T0 + k * 2000;
        sim.advance_to(t);
        scrape::ingest_text(&db, &sim.render(), "demo", Some("sim"), t, false, 10_000)?;
    }
    let head = db.stats()?;
    db.flush()?;
    let s = db.stats()?;
    println!("### Storage\n");
    println!("| data set | series | samples | bytes per sample |\n|---|---|---|---|");
    println!(
        "| A: simulated service, {} s of scrapes every 2 s, in block files (with index) | {} | {} | {:.2} |",
        scrapes * 2,
        s.series,
        s.block_samples,
        s.block_bytes as f64 / s.block_samples as f64
    );
    println!(
        "| A, the last hour of the same run while still in memory (chunks only) | {} | {} | {:.2} |",
        head.series,
        head.head_samples,
        head.head_bytes as f64 / head.head_samples as f64
    );

    // ---- Data set B: 10,000 series, 360 samples each (one hour at 10 s).
    let (n_series, n_scrapes) = if quick { (2_000, 120) } else { (10_000, 360) };
    let labels = synthetic_labels(n_series);
    let mut rows: Vec<Row> = labels
        .iter()
        .map(|l| Row {
            labels: l.clone(),
            t: 0,
            v: 0.0,
        })
        .collect();
    let mut vals = vec![1000.0; n_series];
    let mut rng = Rng::new(42);
    let dir_b = tmp.join("b");
    let dbb = open(&dir_b, SyncMode::Never)?;
    for k in 0..n_scrapes {
        step_values(&mut rng, &mut vals);
        for (r, v) in rows.iter_mut().zip(&vals) {
            r.t = T0 + k as i64 * 10_000;
            r.v = *v;
        }
        dbb.append(&rows)?;
    }
    dbb.flush()?;
    let sb = dbb.stats()?;
    println!(
        "| B: {n_series} synthetic series, half counters, half gauges, {n_scrapes} samples each | {} | {} | {:.2} |",
        sb.series,
        sb.block_samples,
        sb.block_bytes as f64 / sb.block_samples as f64
    );

    // ---- Ingest rates: 120 scrapes of data set B, which is 20 minutes of data, so no block is
    // written during the measurement and the time is all append and log.
    println!("\n### Ingest\n");
    println!("| path | batch | samples per second |\n|---|---|---|");
    let ingest_scrapes = if quick { 30 } else { 120 };
    let ingest = |name: &str, sub: usize, sync: SyncMode, by_ref: bool| -> cepheid::Result<Db> {
        let dir = tmp.join(name);
        let db = open(&dir, sync)?;
        let labels = labels.get(..sub).unwrap_or(&labels);
        let refs = labels
            .iter()
            .map(|l| db.series_ref(l))
            .collect::<Result<Vec<_>, _>>()?;
        let mut rows: Vec<Row> = labels
            .iter()
            .map(|l| Row {
                labels: l.clone(),
                t: 0,
                v: 0.0,
            })
            .collect();
        let mut batch: Vec<(u32, i64, f64)> = refs.iter().map(|id| (*id, 0, 0.0)).collect();
        let mut vals = vec![1000.0; sub];
        let mut rng = Rng::new(7);
        let began = Instant::now();
        for k in 0..ingest_scrapes {
            step_values(&mut rng, &mut vals);
            let t = T0 + k as i64 * 10_000;
            if by_ref {
                for (b, v) in batch.iter_mut().zip(&vals) {
                    (b.1, b.2) = (t, *v);
                }
                db.append_refs(&batch)?;
            } else {
                for (r, v) in rows.iter_mut().zip(&vals) {
                    (r.t, r.v) = (t, *v);
                }
                db.append(&rows)?;
            }
        }
        let rate = (sub * ingest_scrapes) as f64 / began.elapsed().as_secs_f64();
        println!(
            "| {} | {sub} | {rate:.0} |",
            match (by_ref, sync) {
                (false, SyncMode::Never) => "by label set, no fsync",
                (true, SyncMode::Never) => "by series reference, no fsync",
                (false, SyncMode::Always) => "by label set, fsync after every batch",
                (true, SyncMode::Always) => "by series reference, fsync after every batch",
            }
        );
        Ok(db)
    };
    ingest("c1", n_series, SyncMode::Never, false)?;
    ingest("c2", n_series, SyncMode::Never, true)?;
    ingest("c3", 500, SyncMode::Always, false)?;
    ingest("c4", 500, SyncMode::Never, false)?;
    let dbd = ingest("c5", n_series, SyncMode::Always, false)?;
    let held = dbd.stats()?.head_samples;
    drop(dbd);
    let began = Instant::now();
    let reopened = open(&tmp.join("c5"), SyncMode::Never)?;
    println!(
        "\nRecovery: replaying a log of {held} samples took {:.2} s.",
        began.elapsed().as_secs_f64()
    );

    // ---- Query latency.
    println!("\n### Queries (median and 99th percentile over repeated runs)\n");
    println!("| query | points returned | p50 ms | p99 ms |\n|---|---|---|---|");
    let end = T0 + scrapes * 2000;
    let reps = if quick { 5 } else { 30 };
    let hour = 3_600_000.min(scrapes * 2000);
    time_query(
        &db,
        "A: `sum(rate(http_requests_total[1m]))`, 1 h at 15 s",
        "sum(rate(http_requests_total[1m]))",
        end - hour,
        end,
        15_000,
        reps,
    )?;
    time_query(
        &db,
        "A: `sum by (route) (rate(http_requests_total[1m]))`, 1 h at 15 s",
        "sum by (route) (rate(http_requests_total[1m]))",
        end - hour,
        end,
        15_000,
        reps,
    )?;
    time_query(
        &db,
        "A: `histogram_quantile(0.95, sum by (le) (rate(..._bucket[1m])))`, 1 h at 15 s",
        "histogram_quantile(0.95, sum by (le) (rate(http_request_duration_seconds_bucket[1m])))",
        end - hour,
        end,
        15_000,
        reps,
    )?;
    time_query(
        &db,
        "A: `http_requests_total{code=\"500\"}`, whole 2 h at 60 s",
        "http_requests_total{code=\"500\"}",
        T0,
        end,
        60_000,
        reps,
    )?;
    let end_b = T0 + n_scrapes as i64 * 10_000;
    time_query(
        &dbb,
        &format!(
            "B: `sum(rate(bench_requests_total[5m]))`, {} series, last 10 min at 30 s",
            n_series / 2
        ),
        "sum(rate(bench_requests_total[5m]))",
        end_b - 600_000,
        end_b,
        30_000,
        reps.min(10),
    )?;
    time_query(
        &dbb,
        "B: `bench_temperature{id=\"7\"}`, one series, 1 h at 30 s",
        "bench_temperature{id=\"7\"}",
        T0,
        end_b,
        30_000,
        reps,
    )?;
    drop((db, dbb, reopened));

    // ---- Memory per series. Rows are built a batch at a time and dropped, so what remains is
    // the database's own memory.
    println!("\n### Memory\n");
    let n = if quick { 20_000 } else { 100_000 };
    let before = rss_kib();
    let dir_e = tmp.join("e");
    let dbe = open(&dir_e, SyncMode::Never)?;
    for k in 0..10 {
        for chunk in (0..n).step_by(5_000) {
            let rows: Vec<Row> = synthetic_labels_range(chunk..(chunk + 5_000).min(n))
                .into_iter()
                .map(|labels| Row {
                    labels,
                    t: T0 + k * 10_000,
                    v: k as f64,
                })
                .collect();
            dbe.append(&rows)?;
        }
    }
    let after = rss_kib();
    println!(
        "{n} series with five labels and ten samples each: resident memory grew by {:.0} MiB, {:.0} bytes per series.",
        (after - before) as f64 / 1024.0,
        (after - before) as f64 * 1024.0 / n as f64
    );
    drop(dbe);
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}
