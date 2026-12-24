//! A simulated web service that has bad moments.
//!
//! [`Sim`] keeps the counters and histograms of a small HTTP service. Its traffic swells and
//! fades, and every [`PERIOD_SECS`] seconds an incident begins: latency climbs, requests start
//! failing and retries add traffic, then everything recovers slowly. The simulation is driven
//! by a seeded generator and uses only the functions in [`crate::music::math`], so a given
//! seed and time range always produce the same numbers.

use crate::music::Rng;
use crate::music::math::{cos_turns, exp2, log2, sin_turns};
use crate::textfmt::write_sample;

/// Seconds from the start of one incident to the start of the next.
pub const PERIOD_SECS: f64 = 240.0;
/// Seconds after the start of each cycle at which the incident begins.
pub const ONSET_SECS: f64 = 75.0;
const RAMP_SECS: f64 = 6.0;
const HOLD_SECS: f64 = 40.0;
const DECAY_TAU: f64 = 18.0;

/// Histogram bucket upper bounds in seconds.
pub const BOUNDS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];
const BOUND_LABELS: [&str; 12] = [
    "0.005", "0.01", "0.025", "0.05", "0.1", "0.25", "0.5", "1", "2.5", "5", "10", "+Inf",
];

#[derive(Debug)]
struct Route {
    name: &'static str,
    weight: f64,
    median: f64,
    codes: [u64; 3],
    buckets: [u64; 12],
    sum: f64,
    count: u64,
}

/// The simulated service.
#[derive(Debug)]
pub struct Sim {
    rng: Rng,
    start_ms: i64,
    now_ms: i64,
    routes: Vec<Route>,
    queue: f64,
}

const CODES: [&str; 3] = ["200", "404", "500"];

fn smoothstep(x: f64) -> f64 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

impl Sim {
    /// A service that starts calm at `start_ms`.
    pub fn new(start_ms: i64, seed: u64) -> Self {
        let route = |name, weight, median| Route {
            name,
            weight,
            median,
            codes: [0; 3],
            buckets: [0; 12],
            sum: 0.0,
            count: 0,
        };
        Self {
            rng: Rng::new(seed),
            start_ms,
            now_ms: start_ms,
            routes: vec![
                route("/api/items", 0.6, 0.035),
                route("/api/orders", 0.3, 0.060),
                route("/login", 0.1, 0.045),
            ],
            queue: 3.0,
        }
    }

    /// How bad things are at `t_ms`, from 0 (calm) to 1 (worst).
    pub fn severity(&self, t_ms: i64) -> f64 {
        let t = (t_ms - self.start_ms) as f64 / 1000.0;
        if t < 0.0 {
            return 0.0;
        }
        let p = t - (t / PERIOD_SECS).floor() * PERIOD_SECS;
        let since = p - ONSET_SECS;
        if since < 0.0 {
            0.0
        } else if since < RAMP_SECS {
            smoothstep(since / RAMP_SECS)
        } else if since < RAMP_SECS + HOLD_SECS {
            1.0
        } else {
            exp2(-(since - RAMP_SECS - HOLD_SECS) / DECAY_TAU * std::f64::consts::LOG2_E)
        }
    }

    fn gauss(&mut self) -> f64 {
        let u1 = self.rng.unit().max(1e-12);
        let u2 = self.rng.unit();
        (-2.0 * log2(u1) * std::f64::consts::LN_2).sqrt() * cos_turns(u2)
    }

    /// Simulates one-second ticks up to `t_ms`.
    pub fn advance_to(&mut self, t_ms: i64) {
        // After a very long gap, skip the middle so a stalled caller cannot spin for hours.
        if t_ms - self.now_ms > 3_600_000 {
            self.now_ms = t_ms - 3_600_000;
        }
        while self.now_ms + 1000 <= t_ms {
            self.now_ms += 1000;
            self.tick();
        }
    }

    fn tick(&mut self) {
        let t = (self.now_ms - self.start_ms) as f64 / 1000.0;
        let sev = self.severity(self.now_ms);
        let swell = 1.0 + 0.2 * sin_turns(t / 600.0);
        let mean = 60.0 * swell * (1.0 + 0.6 * sev);
        let n = (mean + mean.sqrt() * self.gauss()).round().max(0.0) as u32;
        let slow = 1.0 + 9.0 * sev;
        let p_err = 0.004 + 0.25 * sev;
        for _ in 0..n {
            let mut pick = self.rng.unit();
            let mut ri = 0;
            for (i, r) in self.routes.iter().enumerate() {
                ri = i;
                pick -= r.weight;
                if pick < 0.0 {
                    break;
                }
            }
            let roll = self.rng.unit();
            let code = if roll < p_err {
                2
            } else if roll < p_err + 0.003 {
                1
            } else {
                0
            };
            let g = self.gauss();
            let Some(route) = self.routes.get_mut(ri) else {
                continue;
            };
            let mut lat = route.median * slow * exp2(0.5 * g * std::f64::consts::LOG2_E);
            if code == 2 {
                lat *= 1.4;
            }
            let b = BOUNDS
                .iter()
                .position(|b| lat <= *b)
                .unwrap_or(BOUNDS.len());
            if let Some(c) = route.codes.get_mut(code) {
                *c += 1;
            }
            if let Some(c) = route.buckets.get_mut(b) {
                *c += 1;
            }
            route.sum += lat;
            route.count += 1;
        }
        let g = self.gauss();
        self.queue = (3.0 + 40.0 * sev + 0.8 * g).max(0.0);
    }

    /// The current state in the Prometheus text format.
    pub fn render(&self) -> String {
        let mut out = String::with_capacity(8192);
        out.push_str(
            "# HELP http_requests_total Requests served.\n# TYPE http_requests_total counter\n",
        );
        for r in &self.routes {
            for (code, n) in CODES.iter().zip(r.codes) {
                write_sample(
                    &mut out,
                    "http_requests_total",
                    &[("route", r.name), ("code", code)],
                    n as f64,
                );
            }
        }
        out.push_str("# HELP http_request_duration_seconds Request latency.\n# TYPE http_request_duration_seconds histogram\n");
        for r in &self.routes {
            let mut cum = 0u64;
            for (le, n) in BOUND_LABELS.iter().zip(r.buckets) {
                cum += n;
                write_sample(
                    &mut out,
                    "http_request_duration_seconds_bucket",
                    &[("route", r.name), ("le", le)],
                    cum as f64,
                );
            }
            write_sample(
                &mut out,
                "http_request_duration_seconds_sum",
                &[("route", r.name)],
                r.sum,
            );
            write_sample(
                &mut out,
                "http_request_duration_seconds_count",
                &[("route", r.name)],
                r.count as f64,
            );
        }
        out.push_str("# HELP queue_depth Jobs waiting.\n# TYPE queue_depth gauge\n");
        write_sample(&mut out, "queue_depth", &[], self.queue);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Limits;
    use crate::textfmt;

    #[test]
    fn severity_has_the_documented_shape() {
        let s = Sim::new(0, 1);
        let at = |sec: f64| s.severity((sec * 1000.0) as i64);
        assert_eq!(at(10.0), 0.0);
        assert_eq!(at(ONSET_SECS), 0.0);
        assert!(at(ONSET_SECS + 3.0) > 0.4 && at(ONSET_SECS + 3.0) < 0.6);
        assert_eq!(at(ONSET_SECS + 30.0), 1.0);
        let after = at(ONSET_SECS + RAMP_SECS + HOLD_SECS + DECAY_TAU);
        assert!((after - (-1.0f64).exp()).abs() < 1e-6, "{after}");
        assert!(at(PERIOD_SECS - 1.0) < 0.01);
        assert_eq!(at(PERIOD_SECS + 10.0), 0.0);
        assert_eq!(s.severity(-5), 0.0);
    }

    #[test]
    fn output_parses_and_counters_only_grow() {
        let mut sim = Sim::new(0, 7);
        sim.advance_to(30_000);
        let a = textfmt::parse(&sim.render(), &Limits::default(), 1000).unwrap();
        sim.advance_to(60_000);
        let b = textfmt::parse(&sim.render(), &Limits::default(), 1000).unwrap();
        assert_eq!(a.len(), b.len());
        assert_eq!(a.len(), 9 + 3 * 14 + 1);
        for (x, y) in a.iter().zip(&b) {
            assert_eq!(x.labels, y.labels);
            if !x.labels.metric_name().starts_with("queue") {
                assert!(y.value >= x.value, "{}", x.labels);
            }
        }
        let total: f64 = b
            .iter()
            .filter(|p| p.labels.metric_name() == "http_requests_total")
            .map(|p| p.value)
            .sum();
        assert!(
            total > 60.0 * 60.0 * 0.7 && total < 60.0 * 60.0 * 1.4,
            "{total}"
        );
    }

    #[test]
    fn the_same_seed_gives_the_same_numbers_and_an_incident_hurts() {
        let run = |seed| {
            let mut s = Sim::new(0, seed);
            s.advance_to(150_000);
            s.render()
        };
        assert_eq!(run(3), run(3));
        assert_ne!(run(3), run(4));
        let mut s = Sim::new(0, 5);
        let fails = |s: &Sim| -> u64 { s.routes.iter().map(|r| r.codes[2]).sum() };
        s.advance_to(70_000);
        let calm = fails(&s);
        s.advance_to(120_000);
        let during = fails(&s) - calm;
        assert!(calm < 50 && during > 400, "{calm} {during}");
    }

    #[test]
    fn a_huge_gap_does_not_spin() {
        let mut s = Sim::new(0, 1);
        s.advance_to(10_i64.pow(12));
        assert!(s.now_ms >= 10_i64.pow(12) - 1000);
    }
}
