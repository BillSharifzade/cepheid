//! The HTTP interface: queries, scores, rendering, push, status and the page.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::db::Db;
use crate::error::{Error, Result};
use crate::http::{Handler, Request, Response};
use crate::model::Ts;
use crate::music::math::midi_hz;
use crate::music::synth::{self, MASTER_GAIN, RenderOpts};
use crate::music::{self, Inst, PieceSpec, Score, Signals, voices};
use crate::query::{self, Series, parse_duration};
use crate::scrape::{self, Status};

const PAGE: &str = include_str!("web/index.html");
/// Longest rendering the server will make on request, in seconds of audio.
const MAX_RENDER_SECS: f64 = 120.0;

/// Everything the handlers share.
pub struct App {
    /// The database.
    pub db: Arc<Db>,
    /// The signals behind the music.
    pub signals: Signals,
    /// Scrape target health.
    pub status: Status,
    /// Source of the current time, in milliseconds since the epoch.
    pub clock: Arc<dyn Fn() -> Ts + Send + Sync>,
    /// Largest push body accepted, in bytes.
    pub max_push_bytes: usize,
    renders: Mutex<()>,
    requests: AtomicU64,
    started_ms: Ts,
}

impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App").finish_non_exhaustive()
    }
}

impl App {
    /// Builds the handler state.
    pub fn new(db: Arc<Db>, signals: Signals, status: Status) -> Self {
        Self {
            db,
            signals,
            status,
            clock: Arc::new(scrape::now_ms),
            max_push_bytes: 8 << 20,
            renders: Mutex::new(()),
            requests: AtomicU64::new(0),
            started_ms: scrape::now_ms(),
        }
    }
}

fn json_response(status: u16, v: &Value) -> Response {
    Response::new(
        status,
        "application/json",
        serde_json::to_vec(v).unwrap_or_default(),
    )
}

fn error_response(e: &Error) -> Response {
    let status = match e {
        Error::Io(_) | Error::Corrupt(_) => 500,
        Error::Limit(_) => 422,
        _ => 400,
    };
    json_response(status, &json!({"status": "error", "error": e.to_string()}))
}

/// Parses `now`, `now-5m`, a millisecond count, or an RFC 3339 UTC time.
pub fn parse_time(s: &str, now: Ts) -> Result<Ts> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("now") {
        return match rest.chars().next() {
            None => Ok(now),
            Some('-') => Ok(now.saturating_sub(parse_duration(rest.get(1..).unwrap_or_default())?)),
            Some('+') => Ok(now.saturating_add(parse_duration(rest.get(1..).unwrap_or_default())?)),
            _ => Err(Error::invalid(format!("bad time {s:?}"))),
        };
    }
    if !s.is_empty() && s.len() <= 17 && s.bytes().all(|b| b.is_ascii_digit()) {
        return s
            .parse()
            .map_err(|_| Error::invalid(format!("bad time {s:?}")));
    }
    parse_rfc3339(s).ok_or_else(|| {
        Error::invalid(format!(
            "bad time {s:?}: use now-5m, milliseconds, or 2026-01-02T03:04:05Z"
        ))
    })
}

fn parse_rfc3339(s: &str) -> Option<Ts> {
    let s = s.strip_suffix('Z').or_else(|| s.strip_suffix("+00:00"))?;
    let (date, time) = s.split_once(['T', ' '])?;
    let mut d = date.split('-');
    let (y, m, day): (i64, i64, i64) = (
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
    );
    let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
    let mut t = hms.split(':');
    let (h, mi, sec): (i64, i64, i64) = (
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
    );
    if d.next().is_some()
        || t.next().is_some()
        || !(1..=12).contains(&m)
        || !(1..=31).contains(&day)
        || h > 23
        || mi > 59
        || sec > 60
        || !(1970..=9999).contains(&y)
    {
        return None;
    }
    let ms: i64 = if frac.is_empty() {
        0
    } else if frac.len() <= 9 && frac.bytes().all(|b| b.is_ascii_digit()) {
        format!("{frac:0<3}").get(..3)?.parse().ok()?
    } else {
        return None;
    };
    // Days from civil date (Howard Hinnant's algorithm).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + h) * 60 + mi) * 60_000 + sec * 1000 + ms)
}

fn matrix_json(series: &[Series], instant: bool) -> Value {
    let fmt = |v: f64| {
        if v.is_nan() {
            "NaN".to_owned()
        } else if v.is_infinite() {
            if v > 0.0 {
                "+Inf".to_owned()
            } else {
                "-Inf".to_owned()
            }
        } else {
            v.to_string()
        }
    };
    let result: Vec<Value> = series
        .iter()
        .map(|s| {
            let metric: serde_json::Map<String, Value> = s
                .labels
                .iter()
                .map(|(k, v)| (k.to_owned(), json!(v)))
                .collect();
            let pts: Vec<Value> = s
                .points
                .iter()
                .map(|(t, v)| json!([*t as f64 / 1000.0, fmt(*v)]))
                .collect();
            if instant {
                json!({"metric": metric, "value": pts.first().cloned().unwrap_or(Value::Null)})
            } else {
                json!({"metric": metric, "values": pts})
            }
        })
        .collect();
    json!({"status": "success", "data": {"resultType": if instant {"vector"} else {"matrix"}, "result": result}})
}

fn num_param<T: std::str::FromStr>(r: &Request, name: &str, default: T) -> Result<T> {
    match r.param(name) {
        None => Ok(default),
        Some(v) => v
            .parse()
            .map_err(|_| Error::invalid(format!("bad value for {name}"))),
    }
}

impl App {
    fn now(&self) -> Ts {
        (self.clock)()
    }

    fn time_param(&self, r: &Request, name: &str, default: Ts) -> Result<Ts> {
        r.param(name)
            .map_or(Ok(default), |v| parse_time(v, self.now()))
    }

    fn page(&self) -> Response {
        let mut raw = [0u8; 16];
        if getrandom::fill(&mut raw).is_err() {
            return Response::text(500, "no randomness available\n");
        }
        let nonce: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let csp = format!(
            "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; connect-src 'self'; \
             img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
        );
        Response::new(
            200,
            "text/html; charset=utf-8",
            PAGE.replace("__NONCE__", &nonce),
        )
        .with_header("Content-Security-Policy", &csp)
        .with_header("Referrer-Policy", "no-referrer")
        .with_header("X-Frame-Options", "DENY")
    }

    fn query(&self, r: &Request) -> Result<Response> {
        let q = r
            .param("query")
            .ok_or_else(|| Error::invalid("missing query"))?;
        let expr = query::parse(q)?;
        let now = self.now();
        let ranged = r.param("start").is_some() || r.param("end").is_some();
        if ranged {
            let end = self.time_param(r, "end", now)?;
            let start = self.time_param(r, "start", end.saturating_sub(900_000))?;
            let step = r
                .param("step")
                .map_or(Ok(((end - start) / 240).max(1000)), |s| {
                    parse_duration(s)
                        .or_else(|_| s.parse::<i64>().map_err(|_| Error::invalid("bad step")))
                })?;
            let res = query::query_range(&self.db, &expr, start, end, step)?;
            Ok(json_response(200, &matrix_json(&res, false)))
        } else {
            let t = self.time_param(r, "time", now)?;
            let res = query::query_instant(&self.db, &expr, t)?;
            Ok(json_response(200, &matrix_json(&res, true)))
        }
    }

    /// Chooses the window and composes. Live pieces are aligned to absolute bars so that
    /// consecutive polls agree about harmony; replays cover `from..to` in `duration` seconds.
    fn compose(&self, r: &Request) -> Result<Score> {
        let bar_secs: f64 = num_param(r, "bar", 4.0)?;
        if !(0.5..=30.0).contains(&bar_secs) {
            return Err(Error::invalid("bar must be between 0.5 and 30 seconds"));
        }
        let now = self.now();
        let seed: u64 = num_param(r, "seed", 0)?;
        let spec = if r.param("from").is_some() {
            let to = self.time_param(r, "to", now)?;
            let from = self.time_param(r, "from", to - 3_600_000)?;
            let duration: f64 = num_param(r, "duration", 60.0)?;
            if to <= from || !(duration >= bar_secs && duration <= MAX_RENDER_SECS) {
                return Err(Error::invalid(format!(
                    "need from < to and a duration between one bar and {MAX_RENDER_SECS} s"
                )));
            }
            let bars = (duration / bar_secs).round().max(1.0) as usize;
            PieceSpec {
                from_ms: from,
                step_ms: ((to - from) / bars as i64).max(1),
                bars,
                bar_secs,
                first_bar: 0,
                seed,
                baseline: Some((from, to)),
            }
        } else {
            let bars: usize = num_param(r, "bars", 12)?;
            if !(1..=64).contains(&bars) {
                return Err(Error::invalid("bars must be between 1 and 64"));
            }
            let step = (bar_secs * 1000.0).round() as i64;
            let end = self.time_param(r, "to", now)?.div_euclid(step) * step;
            let from = end - step * bars as i64;
            PieceSpec {
                from_ms: from,
                step_ms: step,
                bars,
                bar_secs,
                first_bar: from.max(0).div_euclid(step) as u64,
                seed,
                baseline: Some((end - 1_800_000, end)),
            }
        };
        music::compose(
            &self.db,
            &voices::default_voices(&self.signals),
            &self.signals,
            &spec,
        )
    }

    fn score(&self, r: &Request) -> Result<Response> {
        let score = self.compose(r)?;
        let events: Vec<Value> = score
            .events
            .iter()
            .map(|e| {
                json!({"t": e.t, "dur": e.dur, "hz": midi_hz(e.midi), "midi": e.midi, "vel": e.vel,
                       "inst": e.inst, "pan": e.pan, "voice": e.voice})
            })
            .collect();
        let instruments: serde_json::Map<String, Value> = [Inst::Pad, Inst::Bell, Inst::Sub, Inst::Glass]
            .iter()
            .map(|i| {
                let d = synth::inst_def(*i);
                let name = serde_json::to_value(i).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
                (name, json!({"partials": d.partials, "attack": d.attack, "tau": d.tau, "release": d.release, "gain": d.gain}))
            })
            .collect();
        Ok(json_response(
            200,
            &json!({"bar_secs": score.bar_secs, "bars": score.bars, "events": events,
                    "instruments": instruments, "master_gain": MASTER_GAIN, "now_ms": self.now()}),
        ))
    }

    fn render_wav(&self, r: &Request) -> Result<Response> {
        let rate: u32 = num_param(r, "rate", 22_050)?;
        if !(8_000..=48_000).contains(&rate) {
            return Err(Error::invalid("rate must be between 8000 and 48000"));
        }
        let Ok(_guard) = self.renders.try_lock() else {
            return Ok(Response::text(429, "another rendering is in progress\n"));
        };
        let score = self.compose(r)?;
        let audio = synth::render(
            &score.events,
            &RenderOpts {
                rate,
                length: Some(score.length() + 4.0),
                reverb: true,
            },
        )?;
        let mono = r.param("mono") == Some("1");
        let mut out = Vec::new();
        music::wav::write(
            &mut out,
            rate,
            if mono { 1 } else { 2 },
            &audio.to_pcm16(mono),
        )?;
        Ok(Response::new(200, "audio/wav", out).with_header(
            "Content-Disposition",
            "attachment; filename=\"cepheid.wav\"",
        ))
    }

    fn push(&self, r: &Request) -> Result<Response> {
        let job = r
            .param("job")
            .filter(|j| !j.is_empty() && j.len() <= 128)
            .ok_or_else(|| Error::invalid("job is required"))?;
        if r.body.len() > self.max_push_bytes {
            return Err(Error::limit("push body is too large"));
        }
        let body = std::str::from_utf8(&r.body).map_err(|_| Error::invalid("body is not UTF-8"))?;
        let (rep, n) = scrape::ingest_text(
            &self.db,
            body,
            job,
            r.param("instance"),
            self.now(),
            true,
            500_000,
        )?;
        Ok(json_response(
            200,
            &json!({"status": "success", "samples": n, "accepted": rep.accepted, "duplicate": rep.duplicate,
                    "out_of_order": rep.out_of_order, "series_limit": rep.series_limit, "invalid": rep.invalid}),
        ))
    }

    fn status(&self) -> Result<Response> {
        let s = self.db.stats()?;
        let targets = self.status.lock().map(|t| t.clone()).unwrap_or_default();
        Ok(json_response(
            200,
            &json!({"version": env!("CARGO_PKG_VERSION"), "now_ms": self.now(), "uptime_s": (self.now() - self.started_ms) / 1000,
                    "series": s.series, "head_samples": s.head_samples, "head_bytes": s.head_bytes,
                    "blocks": s.blocks, "block_bytes": s.block_bytes, "block_samples": s.block_samples,
                    "ingested": s.ingested, "min_t": s.min_t, "max_t": s.max_t, "targets": targets,
                    "queries": {"traffic": self.signals.traffic, "latency": self.signals.latency, "errors": self.signals.errors}}),
        ))
    }

    fn metrics(&self) -> Result<Response> {
        let s = self.db.stats()?;
        let mut out = String::new();
        let mut put = |name: &str, v: f64| crate::textfmt::write_sample(&mut out, name, &[], v);
        put("cepheid_series", s.series as f64);
        put("cepheid_samples_ingested_total", s.ingested as f64);
        put("cepheid_head_samples", s.head_samples as f64);
        put("cepheid_head_bytes", s.head_bytes as f64);
        put("cepheid_blocks", s.blocks as f64);
        put("cepheid_block_bytes", s.block_bytes as f64);
        put(
            "cepheid_http_requests_total",
            self.requests.load(Ordering::Relaxed) as f64,
        );
        Ok(Response::new(
            200,
            "text/plain; version=0.0.4; charset=utf-8",
            out,
        ))
    }
}

impl Handler for App {
    fn handle(&self, r: &Request) -> Response {
        self.requests.fetch_add(1, Ordering::Relaxed);
        let result = match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/") => Ok(self.page()),
            ("GET", "/api/query") => self.query(r),
            ("GET", "/api/score") => self.score(r),
            ("GET", "/api/render.wav") => self.render_wav(r),
            ("GET", "/api/status") => self.status(),
            ("GET", "/metrics") => self.metrics(),
            ("POST", "/api/v1/push") => self.push(r),
            (
                _,
                "/" | "/api/query" | "/api/score" | "/api/render.wav" | "/api/status" | "/metrics"
                | "/api/v1/push",
            ) => Ok(Response::text(405, "method not allowed\n")),
            _ => Ok(Response::text(404, "not found\n")),
        };
        result.unwrap_or_else(|e| error_response(&e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_parse() {
        let now = 1_700_000_000_000;
        assert_eq!(parse_time("now", now).unwrap(), now);
        assert_eq!(parse_time("now-5m", now).unwrap(), now - 300_000);
        assert_eq!(parse_time("now+1h", now).unwrap(), now + 3_600_000);
        assert_eq!(parse_time("12345", now).unwrap(), 12_345);
        assert_eq!(
            parse_time("2023-11-14T22:13:20Z", now).unwrap(),
            1_700_000_000_000
        );
        assert_eq!(
            parse_time("2023-11-14T22:13:20.250Z", now).unwrap(),
            1_700_000_000_250
        );
        assert_eq!(parse_time("1970-01-01T00:00:00Z", now).unwrap(), 0);
        assert_eq!(
            parse_time("2024-02-29T00:00:00Z", now).unwrap(),
            1_709_164_800_000
        );
        for bad in [
            "",
            "yesterday",
            "now-",
            "now*5",
            "2023-13-01T00:00:00Z",
            "2023-11-14",
            "2023-11-14T25:00:00Z",
            "99999999999999999999",
            "now-5y",
        ] {
            assert!(parse_time(bad, now).is_err(), "{bad:?}");
        }
    }
}
