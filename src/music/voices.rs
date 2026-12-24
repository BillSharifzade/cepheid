//! The built-in arrangement: a pad, a bass and a bell that pulses.
//!
//! All three read the same three signals (see [`Signals`]):
//!
//! * traffic sets the pulse: how many bells fall in a bar;
//! * latency sets register and density: slow responses sit lower and the chord thickens;
//! * errors pull the harmony out of tune: a detuned twin of each pad note, then a minor
//!   second and a tritone above the root, and bells that stray off the scale.
//!
//! Harmony itself never depends on the data. A four-chord loop in D dorian turns every two
//! bars, so a calm system is always consonant and changes in the music mean changes in the
//! metrics.

use super::mood::{Bar, Mood, Signals};
use super::{Ctx, Event, Inst, Voice};
use crate::query::Series;

/// Bars per chord.
const BARS_PER_CHORD: u64 = 2;

struct Chord {
    /// Bass note.
    root: i32,
    /// Pad notes above `root + 12`, in the order they join as density grows.
    tones: [i32; 6],
}

// Every note of every chord is in D dorian.
const CHORDS: [Chord; 4] = [
    Chord {
        root: 38,
        tones: [0, 7, 15, 10, 26, 19],
    }, // Dm9: D A F C E A
    Chord {
        root: 43,
        tones: [0, 7, 16, 21, 26, 31],
    }, // G6/9: G D B E A D
    Chord {
        root: 48,
        tones: [0, 7, 16, 23, 26, 19],
    }, // Cmaj9: C G E B D G
    Chord {
        root: 45,
        tones: [0, 7, 15, 10, 26, 19],
    }, // Am9: A E C G B E
];

fn chord_at(abs_bar: u64) -> &'static Chord {
    let i = ((abs_bar / BARS_PER_CHORD) % CHORDS.len() as u64) as usize;
    CHORDS.get(i).unwrap_or(&CHORDS[0])
}

fn starts_chord(abs_bar: u64) -> bool {
    abs_bar.is_multiple_of(BARS_PER_CHORD)
}

/// Evenly spreads `k` onsets over `n` slots; slot 0 is always an onset when `k > 0`.
fn euclid(k: u32, n: u32, slot: u32) -> bool {
    (slot * k) % n < k
}

fn bars_for(signals: &Signals, results: &[Vec<Series>], ctx: &Ctx<'_>) -> Vec<Bar> {
    signals.bars(results, ctx)
}

/// The sustained chord.
#[derive(Debug, Clone, Default)]
pub struct Pad {
    /// The signals it listens to.
    pub signals: Signals,
}

impl Voice for Pad {
    fn name(&self) -> &str {
        "pad"
    }

    fn queries(&self) -> Vec<String> {
        self.signals.queries()
    }

    fn events(&self, results: &[Vec<Series>], ctx: &Ctx<'_>) -> Vec<Event> {
        let mut out = Vec::new();
        for (i, bar) in bars_for(&self.signals, results, ctx).iter().enumerate() {
            let m = bar.mood;
            if !m.active || !starts_chord(bar.index) {
                continue;
            }
            let chord = chord_at(bar.index);
            let octave = if m.register <= -6.0 {
                -12
            } else if m.register >= 5.0 {
                12
            } else {
                0
            };
            let root = f64::from(chord.root + 12 + octave);
            let t = ctx.bar_start(i);
            let dur = ctx.bar_secs * BARS_PER_CHORD as f64;
            let n = m.density as usize;
            for (k, off) in chord.tones.iter().take(n).enumerate() {
                let midi = root + f64::from(*off);
                let pan = if n > 1 {
                    k as f64 / (n - 1) as f64 * 1.2 - 0.6
                } else {
                    0.0
                };
                let vel = 0.30 - 0.02 * k as f64;
                out.push(note(t, dur, midi, vel, Inst::Pad, pan, "pad"));
                if m.sour > 0.02 {
                    let cents = m.sour * 38.0 * (1.0 + 0.15 * (k % 3) as f64);
                    let sign = if k % 2 == 0 { 1.0 } else { -1.0 };
                    out.push(note(
                        t,
                        dur,
                        midi + sign * cents / 100.0,
                        vel * 0.8,
                        Inst::Pad,
                        -pan,
                        "pad",
                    ));
                }
            }
            if m.sour > 0.3 {
                out.push(note(
                    t,
                    dur,
                    root + 1.0,
                    0.22 * m.sour,
                    Inst::Pad,
                    0.3,
                    "pad",
                ));
            }
            if m.sour > 0.65 {
                out.push(note(
                    t,
                    dur,
                    root + 6.0,
                    0.18 * m.sour,
                    Inst::Pad,
                    -0.3,
                    "pad",
                ));
            }
        }
        out
    }
}

/// The low root of each chord.
#[derive(Debug, Clone, Default)]
pub struct Bass {
    /// The signals it listens to.
    pub signals: Signals,
}

impl Voice for Bass {
    fn name(&self) -> &str {
        "bass"
    }

    fn queries(&self) -> Vec<String> {
        self.signals.queries()
    }

    fn events(&self, results: &[Vec<Series>], ctx: &Ctx<'_>) -> Vec<Event> {
        let mut out = Vec::new();
        for (i, bar) in bars_for(&self.signals, results, ctx).iter().enumerate() {
            let m = bar.mood;
            if !m.active || !starts_chord(bar.index) {
                continue;
            }
            let midi = f64::from(chord_at(bar.index).root);
            let heavy = (m.latency_ratio.clamp(1.0, 8.0) - 1.0) / 7.0;
            let t = ctx.bar_start(i);
            let dur = ctx.bar_secs * BARS_PER_CHORD as f64;
            out.push(note(
                t,
                dur,
                midi,
                0.40 + 0.15 * heavy,
                Inst::Sub,
                0.0,
                "bass",
            ));
            if m.sour > 0.5 {
                out.push(note(
                    t,
                    dur,
                    midi + m.sour * 0.25,
                    0.25,
                    Inst::Sub,
                    0.0,
                    "bass",
                ));
            }
        }
        out
    }
}

/// The pulse.
#[derive(Debug, Clone, Default)]
pub struct Bells {
    /// The signals it listens to.
    pub signals: Signals,
}

impl Bells {
    fn bar_notes(&self, i: usize, m: &Mood, abs_bar: u64, ctx: &Ctx<'_>, out: &mut Vec<Event>) {
        let chord = chord_at(abs_bar);
        let chord_pcs: Vec<i32> = chord
            .tones
            .iter()
            .map(|t| (chord.root + 12 + t).rem_euclid(12))
            .collect();
        let scale = ctx.scale;
        let centre = scale.nearest_degree(74.0 + m.register);
        let mut rng = ctx.rng(i, 1);
        let mut degree = centre + rng.below(5) as i32 - 2;
        let slots = 8u32;
        let slot_secs = ctx.bar_secs / f64::from(slots);
        for slot in 0..slots {
            if !euclid(m.pulse, slots, slot) {
                continue;
            }
            let step = rng.below(5) as i32 - 2;
            degree = (degree + step).clamp(centre - 5, centre + 5);
            if rng.unit() < 0.7 {
                degree = nearest_chord_degree(ctx, degree, &chord_pcs);
            }
            let mut midi = f64::from(scale.midi(degree));
            if rng.unit() < m.sour * 0.7 {
                midi += 1.0;
            }
            midi += (rng.unit() * 2.0 - 1.0) * m.sour * 0.35;
            let vel = 0.20 + 0.08 * rng.unit() + 0.06 * m.sour;
            let pan = rng.unit() * 1.2 - 0.6;
            out.push(note(
                ctx.bar_start(i) + f64::from(slot) * slot_secs,
                2.5,
                midi,
                vel,
                Inst::Bell,
                pan,
                "bells",
            ));
        }
    }
}

fn nearest_chord_degree(ctx: &Ctx<'_>, degree: i32, pcs: &[i32]) -> i32 {
    [0, 1, -1, 2, -2]
        .iter()
        .map(|d| degree + d)
        .find(|d| pcs.contains(&ctx.scale.midi(*d).rem_euclid(12)))
        .unwrap_or(degree)
}

impl Voice for Bells {
    fn name(&self) -> &str {
        "bells"
    }

    fn queries(&self) -> Vec<String> {
        self.signals.queries()
    }

    fn events(&self, results: &[Vec<Series>], ctx: &Ctx<'_>) -> Vec<Event> {
        let mut out = Vec::new();
        for (i, bar) in bars_for(&self.signals, results, ctx).iter().enumerate() {
            if bar.mood.active {
                self.bar_notes(i, &bar.mood, bar.index, ctx, &mut out);
            }
        }
        out
    }
}

fn note(t: f64, dur: f64, midi: f64, vel: f64, inst: Inst, pan: f64, voice: &str) -> Event {
    Event {
        t,
        dur,
        midi,
        vel,
        inst,
        pan,
        voice: voice.to_owned(),
    }
}

/// The standard arrangement.
pub fn default_voices(signals: &Signals) -> Vec<Box<dyn Voice>> {
    vec![
        Box::new(Pad {
            signals: signals.clone(),
        }),
        Box::new(Bass {
            signals: signals.clone(),
        }),
        Box::new(Bells {
            signals: signals.clone(),
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::music::Scale;

    #[test]
    fn every_chord_tone_is_in_the_scale() {
        let pcs = Scale::d_dorian().pitch_classes();
        for c in &CHORDS {
            for t in &c.tones {
                assert!(
                    pcs.contains(&(c.root + 12 + t).rem_euclid(12)),
                    "{} + {t}",
                    c.root
                );
            }
            assert!(pcs.contains(&c.root.rem_euclid(12)));
        }
    }

    #[test]
    fn euclid_spreads_onsets_evenly() {
        for k in 1..=8 {
            let onsets: Vec<u32> = (0..8).filter(|s| euclid(k, 8, *s)).collect();
            assert_eq!(onsets.len() as u32, k);
            assert_eq!(onsets[0], 0);
        }
        assert_eq!(
            (0..8).filter(|s| euclid(3, 8, *s)).collect::<Vec<_>>(),
            [0, 3, 6]
        );
    }

    #[test]
    fn harmony_depends_only_on_the_bar_index() {
        assert!(starts_chord(0) && !starts_chord(1) && starts_chord(2));
        assert_eq!(chord_at(0).root, 38);
        assert_eq!(chord_at(1).root, 38);
        assert_eq!(chord_at(2).root, 43);
        assert_eq!(chord_at(8).root, 38);
    }
}
