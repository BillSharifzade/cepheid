//! From three signals (traffic, latency, errors) to a musical state.

use super::math::log2;
use super::{BarInfo, Ctx};
use crate::query::Series;

/// The three queries that drive the built-in voices.
#[derive(Debug, Clone)]
pub struct Signals {
    /// Requests per second.
    pub traffic: String,
    /// A latency in seconds, typically a high quantile.
    pub latency: String,
    /// Fraction of requests that fail, from 0 to 1.
    pub errors: String,
}

impl Default for Signals {
    fn default() -> Self {
        Self {
            traffic: "sum(rate(http_requests_total[12s]))".into(),
            latency: "histogram_quantile(0.95, sum by (le) (rate(http_request_duration_seconds_bucket[12s])))".into(),
            errors: "sum(rate(http_requests_total{code=~\"5..\"}[12s])) / sum(rate(http_requests_total[12s]))".into(),
        }
    }
}

/// How the signals are heard in one bar.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mood {
    /// Whether anything should sound. False when there is no traffic or no data.
    pub active: bool,
    /// Traffic relative to its typical level.
    pub traffic_ratio: f64,
    /// Latency relative to its typical level.
    pub latency_ratio: f64,
    /// Pulses in the bar, 1 to 8 (the bar has eight slots): faster traffic, faster pulse.
    pub pulse: u32,
    /// Semitones to move the melody: slower responses sit lower.
    pub register: f64,
    /// Notes in the sustained chord, 2 to 6: slower responses are denser.
    pub density: u32,
    /// Distance from in tune, 0 to 1, from the error ratio.
    pub sour: f64,
}

fn ratio(value: Option<f64>, base: f64) -> f64 {
    match value {
        Some(v) if v.is_finite() && base.is_finite() && base > 0.0 => {
            (v / base).clamp(1.0 / 64.0, 64.0)
        }
        _ => 1.0,
    }
}

impl Mood {
    /// Computes the mood from raw values and their typical levels.
    pub fn new(
        traffic: Option<f64>,
        latency: Option<f64>,
        errors: Option<f64>,
        base_traffic: f64,
        base_latency: f64,
    ) -> Self {
        let has_traffic = traffic.is_some_and(|t| t.is_finite() && t > 0.0);
        let rt = ratio(traffic, base_traffic);
        let rl = ratio(latency, base_latency);
        let active = has_traffic && rt > 0.03;
        let pulse = (3.0 + 2.5 * log2(rt)).round().clamp(1.0, 8.0) as u32;
        let register = (-2.4 * log2(rl)).round().clamp(-12.0, 7.0);
        let density = (3.0 + (1.1 * log2(rl)).round()).clamp(2.0, 6.0) as u32;
        let raw = errors
            .filter(|e| e.is_finite())
            .map_or(0.0, |e| ((e - 0.01) / 0.14).clamp(0.0, 1.0));
        let sour = raw * raw * (3.0 - 2.0 * raw);
        Self {
            active,
            traffic_ratio: rt,
            latency_ratio: rl,
            pulse,
            register,
            density,
            sour,
        }
    }

    /// A sentence describing the sound, for people who cannot hear it.
    pub fn describe(&self) -> String {
        if !self.active {
            return "Silence: no traffic.".to_owned();
        }
        let pulse = match self.pulse {
            1..=2 => "Sparse pulse",
            3 => "Steady pulse",
            4..=5 => "Quickening pulse",
            _ => "Racing pulse",
        };
        let weight = match self.latency_ratio {
            r if r < 0.6 => "light, high and airy",
            r if r < 1.6 => "even and mid-range",
            r if r < 4.0 => "low and thickening",
            _ => "low, dense and heavy",
        };
        let tuning = match self.sour {
            s if s < 0.05 => "in tune",
            s if s < 0.35 => "fraying",
            s if s < 0.7 => "out of tune",
            _ => "badly out of tune",
        };
        format!("{pulse}, {weight}, {tuning}.")
    }
}

/// One bar of signal values and the mood they produce.
#[derive(Debug, Clone, Copy)]
pub struct Bar {
    /// Absolute bar index.
    pub index: u64,
    /// Requests per second.
    pub traffic: Option<f64>,
    /// Latency in seconds.
    pub latency: Option<f64>,
    /// Error ratio.
    pub errors: Option<f64>,
    /// What the music does.
    pub mood: Mood,
}

impl Bar {
    /// Display form of the bar.
    pub fn info(&self, t0: f64) -> BarInfo {
        BarInfo {
            index: self.index,
            t0,
            traffic: self.traffic,
            latency: self.latency,
            errors: self.errors,
            text: self.mood.describe(),
            active: self.mood.active,
            sour: self.mood.sour,
        }
    }
}

impl Signals {
    /// The queries in the order [`Signals::bars`] expects their results.
    pub fn queries(&self) -> Vec<String> {
        vec![
            self.traffic.clone(),
            self.latency.clone(),
            self.errors.clone(),
        ]
    }

    /// Reads the three results (in [`Signals::queries`] order) into one [`Bar`] per bar.
    /// When a query returns several series, the first one is used.
    pub fn bars(&self, results: &[Vec<Series>], ctx: &Ctx<'_>) -> Vec<Bar> {
        let column = |i: usize| -> Vec<Option<f64>> {
            results
                .get(i)
                .and_then(|r| r.first())
                .map_or_else(|| vec![None; ctx.bars], |s| ctx.per_bar(s))
        };
        let (t, l, e) = (column(0), column(1), column(2));
        let base = |i: usize| ctx.baselines.get(i).copied().unwrap_or(f64::NAN);
        (0..ctx.bars)
            .map(|i| {
                let get = |c: &Vec<Option<f64>>| c.get(i).copied().flatten();
                let (tv, lv, ev) = (get(&t), get(&l), get(&e));
                Bar {
                    index: ctx.first_bar + i as u64,
                    traffic: tv,
                    latency: lv,
                    errors: ev,
                    mood: Mood::new(tv, lv, ev, base(0), base(1)),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calm_is_steady_and_in_tune() {
        let m = Mood::new(Some(60.0), Some(0.09), Some(0.004), 60.0, 0.09);
        assert!(m.active);
        assert_eq!((m.pulse, m.density), (3, 3));
        assert_eq!((m.register, m.sour), (0.0, 0.0));
        assert_eq!(m.describe(), "Steady pulse, even and mid-range, in tune.");
    }

    #[test]
    fn an_incident_quickens_lowers_thickens_and_sours() {
        let m = Mood::new(Some(100.0), Some(0.9), Some(0.25), 60.0, 0.09);
        assert!(m.pulse >= 4);
        assert!(m.register <= -6.0);
        assert!(m.density >= 5);
        assert_eq!(m.sour, 1.0);
        assert!(m.describe().contains("badly out of tune"));
    }

    #[test]
    fn silence_without_traffic_or_data() {
        assert!(!Mood::new(Some(0.0), Some(0.1), None, 60.0, 0.1).active);
        assert!(!Mood::new(None, None, None, 60.0, 0.1).active);
        assert!(!Mood::new(Some(f64::NAN), None, None, 60.0, 0.1).active);
        assert_eq!(
            Mood::new(None, None, None, 60.0, 0.1).describe(),
            "Silence: no traffic."
        );
    }

    #[test]
    fn missing_baselines_and_wild_values_stay_in_range() {
        for (t, l, e) in [
            (1e300, 1e300, 1e300),
            (1e-300, 1e-300, -5.0),
            (f64::INFINITY, f64::NAN, f64::NAN),
        ] {
            let m = Mood::new(Some(t), Some(l), Some(e), f64::NAN, 0.0);
            assert!((1..=9).contains(&m.pulse) && (2..=6).contains(&m.density));
            assert!((0.0..=1.0).contains(&m.sour) && (-12.0..=7.0).contains(&m.register));
        }
    }
}
