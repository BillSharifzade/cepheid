//! Collection: scraping targets on a timer and ingesting pushed text.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::Target;
use crate::db::{AppendReport, Db, Row};
use crate::error::{Error, Result};
use crate::http;
use crate::model::{Labels, NAME_LABEL, Ts};
use crate::textfmt;

/// The most recent outcome for one target.
#[derive(Debug, Clone, Serialize)]
pub struct TargetStatus {
    /// `job` label.
    pub job: String,
    /// Address.
    pub url: String,
    /// Whether the last scrape worked.
    pub up: bool,
    /// When the last scrape finished, in milliseconds since the epoch.
    pub last_scrape_ms: Option<Ts>,
    /// Why the last scrape failed.
    pub last_error: Option<String>,
    /// Samples in the last successful scrape.
    pub samples: u64,
    /// How long the last scrape took.
    pub duration_ms: u64,
}

/// Shared view of every target's status.
pub type Status = Arc<Mutex<Vec<TargetStatus>>>;

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> Ts {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(i64::MAX as u128) as i64)
}

/// The `host:port` part of a URL, used as the `instance` label.
pub fn instance_of(url: &str) -> String {
    let rest = url.strip_prefix("http://").unwrap_or(url);
    rest.split('/').next().unwrap_or(rest).to_owned()
}

/// Parses `body` and appends it with `job` and `instance` labels. When `honor_timestamps` is
/// false, or a line has no timestamp, `now` is used.
pub fn ingest_text(
    db: &Db,
    body: &str,
    job: &str,
    instance: Option<&str>,
    now: Ts,
    honor_timestamps: bool,
    max_samples: usize,
) -> Result<(AppendReport, usize)> {
    let parsed = textfmt::parse(body, &db.options().limits, max_samples)?;
    let n = parsed.len();
    let rows: Vec<Row> = parsed
        .into_iter()
        .map(|p| {
            let mut pairs: Vec<(&str, &str)> = p
                .labels
                .iter()
                .filter(|(k, _)| *k != "job" && *k != "instance")
                .collect();
            pairs.push(("job", job));
            if let Some(i) = instance {
                pairs.push(("instance", i));
            }
            Row {
                labels: Labels::from_pairs(pairs),
                t: if honor_timestamps {
                    p.ts.unwrap_or(now)
                } else {
                    now
                },
                v: p.value,
            }
        })
        .collect();
    Ok((db.append(&rows)?, n))
}

/// Scrapes a target once and stores the result, plus `up` and two bookkeeping series.
pub fn scrape_once(db: &Db, target: &Target) -> TargetStatus {
    let started = Instant::now();
    let now = now_ms();
    let instance = instance_of(&target.url);
    let outcome = fetch(target).and_then(|body| {
        ingest_text(
            db,
            &body,
            &target.job,
            Some(&instance),
            now,
            false,
            target.max_samples,
        )
    });
    let elapsed = started.elapsed();
    let (up, samples, err) = match &outcome {
        Ok((_, n)) => (true, *n as u64, None),
        Err(e) => (false, 0, Some(e.to_string())),
    };
    let auto = |name: &str, v: f64| Row {
        labels: Labels::from_pairs([
            (NAME_LABEL, name),
            ("job", target.job.as_str()),
            ("instance", instance.as_str()),
        ]),
        t: now,
        v,
    };
    let rows = [
        auto("up", f64::from(u8::from(up))),
        auto("scrape_duration_seconds", elapsed.as_secs_f64()),
        auto("scrape_samples_scraped", samples as f64),
    ];
    let _ = db.append(&rows);
    TargetStatus {
        job: target.job.clone(),
        url: target.url.clone(),
        up,
        last_scrape_ms: Some(now),
        last_error: err,
        samples,
        duration_ms: elapsed.as_millis() as u64,
    }
}

fn fetch(target: &Target) -> Result<String> {
    let r = http::get(&target.url, target.timeout, target.max_body)?;
    if r.status != 200 {
        return Err(Error::invalid(format!(
            "target answered with status {}",
            r.status
        )));
    }
    String::from_utf8(r.body).map_err(|_| Error::invalid("response is not UTF-8"))
}

/// Starts one thread per target. They stop when `stop` is set.
pub fn spawn(
    db: Arc<Db>,
    targets: Vec<Target>,
    stop: Arc<AtomicBool>,
    status: Status,
) -> Vec<JoinHandle<()>> {
    targets
        .into_iter()
        .enumerate()
        .filter_map(|(i, target)| {
            let (db, stop, status) = (db.clone(), stop.clone(), status.clone());
            std::thread::Builder::new()
                .name(format!("scrape-{}", target.job))
                .spawn(move || {
                    let mut next = Instant::now();
                    while !stop.load(Ordering::SeqCst) {
                        let st = scrape_once(&db, &target);
                        if let Ok(mut all) = status.lock()
                            && let Some(slot) = all.get_mut(i)
                        {
                            *slot = st;
                        }
                        next += target.interval;
                        if next < Instant::now() {
                            next = Instant::now();
                        }
                        while Instant::now() < next && !stop.load(Ordering::SeqCst) {
                            std::thread::sleep(
                                Duration::from_millis(50).min(next - Instant::now()),
                            );
                        }
                    }
                })
                .ok()
        })
        .collect()
}

/// Initial status entries for `targets`.
pub fn initial_status(targets: &[Target]) -> Status {
    Arc::new(Mutex::new(
        targets
            .iter()
            .map(|t| TargetStatus {
                job: t.job.clone(),
                url: t.url.clone(),
                up: false,
                last_scrape_ms: None,
                last_error: Some("not scraped yet".into()),
                samples: 0,
                duration_ms: 0,
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Options;
    use crate::http::{Request, Response, ServerConfig, serve};
    use crate::index::Matcher;

    #[test]
    fn scraping_a_live_target_stores_samples_and_up() {
        let l = crate::http::bind_in_range("127.0.0.1", 21702..=21719).unwrap();
        let port = l.local_addr().unwrap().port();
        let srv = serve(
            l,
            Arc::new(|_: &Request| Response::text(200, "x_total{a=\"b\"} 5\ny 2.5\n")),
            ServerConfig::default(),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), Options::default()).unwrap();
        let t = Target {
            job: "j".into(),
            url: format!("http://127.0.0.1:{port}/metrics"),
            interval: Duration::from_secs(1),
            timeout: Duration::from_secs(2),
            max_body: 1 << 20,
            max_samples: 100,
        };
        let st = scrape_once(&db, &t);
        assert!(st.up && st.samples == 2, "{st:?}");
        let got = db
            .select(&[Matcher::eq("__name__", "x_total")], i64::MIN, i64::MAX)
            .unwrap();
        assert_eq!(got[0].labels.get("job"), Some("j"));
        assert_eq!(
            got[0].labels.get("instance"),
            Some(format!("127.0.0.1:{port}").as_str())
        );
        let up = db
            .select(&[Matcher::eq("__name__", "up")], i64::MIN, i64::MAX)
            .unwrap();
        assert_eq!(up[0].samples(i64::MIN, i64::MAX).unwrap()[0].v, 1.0);
        srv.shutdown();
        let st = scrape_once(&db, &t);
        assert!(!st.up && st.last_error.is_some());
        let up = db
            .select(&[Matcher::eq("__name__", "up")], i64::MIN, i64::MAX)
            .unwrap();
        assert_eq!(
            up[0]
                .samples(i64::MIN, i64::MAX)
                .unwrap()
                .last()
                .map(|s| s.v),
            Some(0.0)
        );
    }

    #[test]
    fn pushed_text_keeps_or_replaces_timestamps_and_overrides_job_labels() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), Options::default()).unwrap();
        let body = "m{job=\"spoof\"} 1 5000\nm{job=\"spoof\",x=\"1\"} 2\n";
        let (rep, n) = ingest_text(&db, body, "real", Some("i"), 9000, true, 10).unwrap();
        assert_eq!((rep.accepted, n), (2, 2));
        let got = db
            .select(&[Matcher::eq("job", "real")], i64::MIN, i64::MAX)
            .unwrap();
        let mut ts: Vec<i64> = got
            .iter()
            .flat_map(|s| s.samples(i64::MIN, i64::MAX).unwrap())
            .map(|s| s.t)
            .collect();
        ts.sort_unstable();
        assert_eq!(ts, [5000, 9000]);
        assert!(ingest_text(&db, "bad line", "j", None, 1, true, 10).is_err());
        assert!(ingest_text(&db, "a 1\nb 2\nc 3", "j", None, 1, true, 2).is_err());
    }

    #[test]
    fn instances_are_the_authority() {
        assert_eq!(
            instance_of("http://127.0.0.1:21701/metrics"),
            "127.0.0.1:21701"
        );
        assert_eq!(instance_of("http://host"), "host");
    }
}
