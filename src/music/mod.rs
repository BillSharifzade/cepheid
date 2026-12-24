//! Turning metrics into music.
//!
//! The mapping lives here, in Rust, and nowhere else. A [`Voice`] reads query results and
//! returns [`Event`]s; [`compose`] gathers them into a [`Score`]; [`synth`] renders a score
//! to samples; the web page receives the same score as JSON and only has to play it.

pub mod math;
pub mod mood;
pub mod svg;
pub mod synth;
pub mod voices;
pub mod wav;

use std::collections::HashMap;

use serde::Serialize;

use crate::db::Db;
use crate::error::{Error, Result};
use crate::model::Ts;
use crate::query::{self, Series};

pub use mood::{Bar, Mood, Signals};

/// The sounds a score can ask for. Their definitions are in [`synth::inst_def`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Inst {
    /// A slow, soft sustained tone.
    Pad,
    /// A struck, inharmonic tone with a long decay.
    Bell,
    /// A low sine.
    Sub,
    /// A thin, bright, quickly fading tone.
    Glass,
}

/// One note.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Event {
    /// Start in seconds from the start of the piece.
    pub t: f64,
    /// Seconds the note is held before its release begins.
    pub dur: f64,
    /// Pitch as a MIDI note number; fractions are cents.
    pub midi: f64,
    /// Loudness in `[0, 1]`.
    pub vel: f64,
    /// Sound.
    pub inst: Inst,
    /// Stereo position in `[-1, 1]`.
    pub pan: f64,
    /// Name of the voice that produced the note.
    pub voice: String,
}

/// A fixed scale. Voices pick pitches from it so that calm music is always consonant.
#[derive(Debug, Clone)]
pub struct Scale {
    /// MIDI note of degree 0.
    pub base: i32,
    /// Semitones of each degree above the base within an octave.
    pub steps: [i32; 7],
}

impl Scale {
    /// D dorian: D E F G A B C, with degree 0 at D4.
    pub fn d_dorian() -> Self {
        Self {
            base: 62,
            steps: [0, 2, 3, 5, 7, 9, 10],
        }
    }

    /// MIDI note of scale degree `idx` (degree 7 is the octave above degree 0).
    pub fn midi(&self, idx: i32) -> i32 {
        let step = self
            .steps
            .get(idx.rem_euclid(7) as usize)
            .copied()
            .unwrap_or(0);
        self.base + 12 * idx.div_euclid(7) + step
    }

    /// Degree whose note is nearest to `midi`.
    pub fn nearest_degree(&self, midi: f64) -> i32 {
        let guess = ((midi - f64::from(self.base)) * 7.0 / 12.0).floor() as i32;
        (guess - 2..=guess + 2)
            .min_by(|a, b| {
                let da = (f64::from(self.midi(*a)) - midi).abs();
                let db = (f64::from(self.midi(*b)) - midi).abs();
                da.total_cmp(&db).then(a.cmp(b))
            })
            .unwrap_or(guess)
    }

    /// Pitch classes (0 to 11) in the scale.
    pub fn pitch_classes(&self) -> Vec<i32> {
        self.steps
            .iter()
            .map(|s| (self.base + s).rem_euclid(12))
            .collect()
    }
}

/// A small deterministic random number generator (SplitMix64).
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    /// Seeds the generator.
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// Next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform in `0..n` (`n > 0`).
    pub fn below(&mut self, n: u32) -> u32 {
        (((self.next_u64() >> 32) * u64::from(n.max(1))) >> 32) as u32
    }
}

/// What a voice is told about the piece being composed.
#[derive(Debug)]
pub struct Ctx<'a> {
    /// Timestamp where the piece's data starts, in milliseconds.
    pub from_ms: Ts,
    /// Data covered by one bar, in milliseconds.
    pub step_ms: i64,
    /// Number of bars.
    pub bars: usize,
    /// Absolute index of the first bar. Harmony and random choices depend on it.
    pub first_bar: u64,
    /// Length of a bar in seconds of audio.
    pub bar_secs: f64,
    /// Seed mixed into random choices.
    pub seed: u64,
    /// The scale to play in.
    pub scale: &'a Scale,
    /// Typical value (median) of each query the voice asked for, in the same order.
    pub baselines: &'a [f64],
}

impl Ctx<'_> {
    /// Start of bar `i` in seconds.
    pub fn bar_start(&self, i: usize) -> f64 {
        i as f64 * self.bar_secs
    }

    /// A random generator for bar `i`, the same whatever window the piece starts at.
    pub fn rng(&self, i: usize, salt: u64) -> Rng {
        let abs = self.first_bar.wrapping_add(i as u64);
        Rng::new(
            self.seed
                ^ abs.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                ^ salt.wrapping_mul(0xc2b2_ae3d_27d4_eb4f),
        )
    }

    /// One value per bar from a result series: the value evaluated at the end of the bar.
    pub fn per_bar(&self, s: &Series) -> Vec<Option<f64>> {
        let mut out = vec![None; self.bars];
        for (t, v) in &s.points {
            let k = (t - self.from_ms) / self.step_ms - 1;
            if (t - self.from_ms) % self.step_ms == 0
                && k >= 0
                && let Some(slot) = out.get_mut(k as usize)
            {
                *slot = Some(*v);
            }
        }
        out
    }
}

/// Something that plays a part of the piece. Implement this to give a metric a sound.
pub trait Voice {
    /// A short name, stored on each event.
    fn name(&self) -> &str;

    /// The queries this voice listens to. Each is evaluated once per bar.
    fn queries(&self) -> Vec<String>;

    /// Turns the results (one entry per query, in order) into notes. Times are in seconds
    /// from the start of the piece; use [`Ctx::bar_start`] for the start of a bar.
    fn events(&self, results: &[Vec<Series>], ctx: &Ctx<'_>) -> Vec<Event>;
}

/// Describes one bar for display.
#[derive(Debug, Clone, Serialize)]
pub struct BarInfo {
    /// Absolute index.
    pub index: u64,
    /// Start in seconds.
    pub t0: f64,
    /// Requests per second.
    pub traffic: Option<f64>,
    /// Latency in seconds.
    pub latency: Option<f64>,
    /// Error ratio.
    pub errors: Option<f64>,
    /// Plain-language description of what the music is saying.
    pub text: String,
    /// Whether anything plays.
    pub active: bool,
    /// How far out of tune the harmony is, 0 to 1.
    pub sour: f64,
}

/// A composed piece.
#[derive(Debug, Clone, Serialize)]
pub struct Score {
    /// Seconds per bar.
    pub bar_secs: f64,
    /// Per-bar description.
    pub bars: Vec<BarInfo>,
    /// Every note, in time order.
    pub events: Vec<Event>,
}

impl Score {
    /// Seconds from the start to the end of the last bar.
    pub fn length(&self) -> f64 {
        self.bars.len() as f64 * self.bar_secs
    }
}

/// What to compose.
#[derive(Debug, Clone)]
pub struct PieceSpec {
    /// Start of the data.
    pub from_ms: Ts,
    /// Data per bar.
    pub step_ms: i64,
    /// Number of bars.
    pub bars: usize,
    /// Audio seconds per bar.
    pub bar_secs: f64,
    /// Absolute index of the first bar.
    pub first_bar: u64,
    /// Random seed.
    pub seed: u64,
    /// Period used to decide what "typical" traffic and latency are. `None` uses the piece
    /// itself.
    pub baseline: Option<(Ts, Ts)>,
}

/// Most bars one piece may have.
pub const MAX_BARS: usize = 2048;

fn median(mut v: Vec<f64>) -> f64 {
    v.retain(|x| x.is_finite());
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    match (v.get(n / 2), v.get((n - 1) / 2)) {
        (Some(a), Some(b)) => (a + b) / 2.0,
        _ => f64::NAN,
    }
}

fn flatten(series: &[Series]) -> Vec<f64> {
    series
        .iter()
        .flat_map(|s| s.points.iter().map(|p| p.1))
        .collect()
}

/// Evaluates the queries of `signals` and `voices` over the piece and collects the notes.
pub fn compose(
    db: &Db,
    voices: &[Box<dyn Voice>],
    signals: &Signals,
    spec: &PieceSpec,
) -> Result<Score> {
    if spec.bars == 0 || spec.bars > MAX_BARS {
        return Err(Error::invalid(format!(
            "a piece has between 1 and {MAX_BARS} bars"
        )));
    }
    if spec.step_ms <= 0 || !(spec.bar_secs > 0.0 && spec.bar_secs <= 60.0) {
        return Err(Error::invalid("bar length and data step must be positive"));
    }
    let scale = Scale::d_dorian();
    let mut wanted: Vec<String> = signals.queries();
    for v in voices {
        for q in v.queries() {
            if !wanted.contains(&q) {
                wanted.push(q);
            }
        }
    }
    let last = spec
        .from_ms
        .saturating_add(spec.step_ms.saturating_mul(spec.bars as i64));
    let mut results: HashMap<String, Vec<Series>> = HashMap::new();
    let mut baselines: HashMap<String, f64> = HashMap::new();
    for q in &wanted {
        let expr = query::parse(q)?;
        let first = spec.from_ms.saturating_add(spec.step_ms);
        let res = query::query_range(db, &expr, first, last, spec.step_ms)?;
        let base = match spec.baseline {
            Some((b0, b1)) if b1 > b0 => {
                let step = ((b1 - b0) / 120).max(1);
                median(flatten(&query::query_range(db, &expr, b0, b1, step)?))
            }
            _ => median(flatten(&res)),
        };
        baselines.insert(q.clone(), base);
        results.insert(q.clone(), res);
    }
    let ctx_for = |qs: &[String]| -> Vec<f64> {
        qs.iter()
            .map(|q| baselines.get(q).copied().unwrap_or(f64::NAN))
            .collect()
    };
    let gather = |qs: &[String]| -> Vec<Vec<Series>> {
        qs.iter()
            .map(|q| results.get(q).cloned().unwrap_or_default())
            .collect()
    };
    let mut events = Vec::new();
    for v in voices {
        let qs = v.queries();
        let base = ctx_for(&qs);
        let ctx = make_ctx(spec, &scale, &base);
        let name = v.name().to_owned();
        for mut e in v.events(&gather(&qs), &ctx) {
            if e.voice.is_empty() {
                e.voice.clone_from(&name);
            }
            events.push(sanitize(e));
        }
    }
    events.sort_by(|a, b| {
        a.t.total_cmp(&b.t)
            .then(a.midi.total_cmp(&b.midi))
            .then_with(|| a.voice.cmp(&b.voice))
    });
    let sq = signals.queries();
    let base = ctx_for(&sq);
    let ctx = make_ctx(spec, &scale, &base);
    let bars = signals
        .bars(&gather(&sq), &ctx)
        .iter()
        .enumerate()
        .map(|(i, b)| b.info(ctx.bar_start(i)))
        .collect();
    Ok(Score {
        bar_secs: spec.bar_secs,
        bars,
        events,
    })
}

fn make_ctx<'a>(spec: &PieceSpec, scale: &'a Scale, baselines: &'a [f64]) -> Ctx<'a> {
    Ctx {
        from_ms: spec.from_ms,
        step_ms: spec.step_ms,
        bars: spec.bars,
        first_bar: spec.first_bar,
        bar_secs: spec.bar_secs,
        seed: spec.seed,
        scale,
        baselines,
    }
}

/// Keeps a voice's output inside the ranges the renderer and the page rely on.
fn sanitize(mut e: Event) -> Event {
    let fin =
        |x: f64, lo: f64, hi: f64, dflt: f64| if x.is_finite() { x.clamp(lo, hi) } else { dflt };
    e.t = fin(e.t, 0.0, 1e6, 0.0);
    e.dur = fin(e.dur, 0.0, 120.0, 0.0);
    e.midi = fin(e.midi, 12.0, 120.0, 60.0);
    e.vel = fin(e.vel, 0.0, 1.0, 0.0);
    e.pan = fin(e.pan, -1.0, 1.0, 0.0);
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_degrees_and_pitch_classes() {
        let s = Scale::d_dorian();
        assert_eq!(s.midi(0), 62);
        assert_eq!(s.midi(2), 65);
        assert_eq!(s.midi(7), 74);
        assert_eq!(s.midi(-1), 60);
        assert_eq!(s.midi(-7), 50);
        let mut pcs = s.pitch_classes();
        pcs.sort_unstable();
        assert_eq!(pcs, [0, 2, 4, 5, 7, 9, 11]);
        assert_eq!(s.nearest_degree(65.2), 2);
        assert_eq!(s.nearest_degree(61.0), -1);
    }

    #[test]
    fn rng_is_reproducible_and_spread() {
        let mut a = Rng::new(7);
        let mut b = Rng::new(7);
        assert_eq!((a.next_u64(), a.unit()), (b.next_u64(), b.unit()));
        let mut r = Rng::new(1);
        let mut seen = [0u32; 5];
        for _ in 0..5000 {
            seen[r.below(5) as usize] += 1;
        }
        assert!(seen.iter().all(|c| *c > 800), "{seen:?}");
    }

    #[test]
    fn medians() {
        assert_eq!(median(vec![3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(vec![4.0, 1.0, 2.0, 3.0]), 2.5);
        assert!(median(vec![f64::NAN]).is_nan());
        assert!(median(vec![]).is_nan());
    }
}
