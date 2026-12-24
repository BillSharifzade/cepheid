//! A small additive synthesiser with a room.
//!
//! Each note is a sum of sine partials under a raised-cosine attack, an optional exponential
//! decay and a raised-cosine release, so no note starts or ends with a step. Sines come from a
//! rotating phasor, and all mathematics goes through [`super::math`], so the same events
//! produce the same samples on any machine. The mix passes through a Freeverb-style room
//! and a soft limiter that never exceeds 0.95.

use super::math::{cos_turns, exp2, midi_hz, sin_turns, tanh};
use super::{Event, Inst};
use crate::error::{Error, Result};

/// Gain applied to the sum of all notes before the room.
pub const MASTER_GAIN: f64 = 0.5;
/// The limiter never lets a sample exceed this.
pub const CEILING: f64 = 0.95;
/// Seconds of reverb tail appended after the last note.
pub const TAIL_SECS: f64 = 5.0;
/// Longest piece rendered, in seconds.
pub const MAX_SECS: f64 = 600.0;

/// How an instrument sounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InstDef {
    /// `(frequency ratio, amplitude)` of each partial.
    pub partials: &'static [(f64, f64)],
    /// Seconds of the raised-cosine fade in.
    pub attack: f64,
    /// Decay time constant in seconds; zero means the note is sustained.
    pub tau: f64,
    /// Seconds of the raised-cosine fade out after the note's duration.
    pub release: f64,
    /// Loudness of the instrument relative to the others.
    pub gain: f64,
}

/// The definition of an instrument. The web page receives these numbers too.
pub fn inst_def(inst: Inst) -> InstDef {
    match inst {
        Inst::Pad => InstDef {
            partials: &[(1.0, 1.0), (2.0, 0.28), (3.0, 0.10), (4.0, 0.04)],
            attack: 1.8,
            tau: 0.0,
            release: 3.0,
            gain: 0.20,
        },
        Inst::Bell => InstDef {
            partials: &[
                (1.0, 1.0),
                (2.0, 0.35),
                (2.76, 0.22),
                (5.4, 0.10),
                (8.93, 0.04),
            ],
            attack: 0.03,
            tau: 1.3,
            release: 0.6,
            gain: 0.30,
        },
        Inst::Sub => InstDef {
            partials: &[(1.0, 1.0), (2.0, 0.12)],
            attack: 1.0,
            tau: 0.0,
            release: 2.5,
            gain: 0.30,
        },
        Inst::Glass => InstDef {
            partials: &[(1.0, 1.0), (3.0, 0.30), (5.0, 0.12), (7.0, 0.05)],
            attack: 0.02,
            tau: 0.7,
            release: 0.4,
            gain: 0.20,
        },
    }
}

/// Amplitude envelope of a note at `s` seconds after its start. The page uses the same formula.
pub fn envelope(def: &InstDef, dur: f64, s: f64) -> f64 {
    let a = if s < def.attack {
        0.5 - 0.5 * cos_turns(0.5 * s / def.attack)
    } else {
        1.0
    };
    let d = if def.tau > 0.0 {
        exp2(-s / def.tau * std::f64::consts::LOG2_E)
    } else {
        1.0
    };
    let r = if s <= dur {
        1.0
    } else if s >= dur + def.release {
        0.0
    } else {
        0.5 + 0.5 * cos_turns(0.5 * (s - dur) / def.release)
    };
    a * d * r
}

/// Rendered audio, before conversion to integers.
#[derive(Debug, Clone)]
pub struct Audio {
    /// Samples per second.
    pub rate: u32,
    /// Left channel.
    pub left: Vec<f32>,
    /// Right channel.
    pub right: Vec<f32>,
}

/// Settings for [`render`].
#[derive(Debug, Clone, Copy)]
pub struct RenderOpts {
    /// Samples per second, 8000 to 96000.
    pub rate: u32,
    /// Length in seconds; `None` ends after the last note plus [`TAIL_SECS`].
    pub length: Option<f64>,
    /// Whether to add the room.
    pub reverb: bool,
}

impl Default for RenderOpts {
    fn default() -> Self {
        Self {
            rate: 44_100,
            length: None,
            reverb: true,
        }
    }
}

/// Renders events to stereo audio.
pub fn render(events: &[Event], opts: &RenderOpts) -> Result<Audio> {
    if !(8_000..=96_000).contains(&opts.rate) {
        return Err(Error::invalid("sample rate must be between 8000 and 96000"));
    }
    let rate = f64::from(opts.rate);
    let end = events
        .iter()
        .map(|e| e.t + e.dur + inst_def(e.inst).release)
        .fold(0.0, f64::max);
    let secs = opts.length.unwrap_or(end + TAIL_SECS);
    if !(secs.is_finite() && secs > 0.0 && secs <= MAX_SECS) {
        return Err(Error::limit(format!(
            "a rendering may last at most {MAX_SECS} seconds"
        )));
    }
    let frames = (secs * rate).ceil() as usize;
    let mut left = vec![0.0f32; frames];
    let mut right = vec![0.0f32; frames];
    for e in events {
        add_note(&mut left, &mut right, e, rate);
    }
    if opts.reverb {
        Room::new(opts.rate).process(&mut left, &mut right);
    }
    for x in left.iter_mut().chain(right.iter_mut()) {
        *x = limit(f64::from(*x) * MASTER_GAIN) as f32;
    }
    Ok(Audio {
        rate: opts.rate,
        left,
        right,
    })
}

/// Soft limiter: linear below 0.7, then a tanh knee that approaches [`CEILING`].
fn limit(x: f64) -> f64 {
    let a = x.abs();
    if a <= 0.7 {
        return x;
    }
    let knee = CEILING - 0.7;
    (0.7 + knee * tanh((a - 0.7) / knee)).copysign(x)
}

fn add_note(left: &mut [f32], right: &mut [f32], e: &Event, rate: f64) {
    let def = inst_def(e.inst);
    let f0 = midi_hz(e.midi);
    let start = (e.t * rate).round() as usize;
    let len = ((e.dur + def.release) * rate).ceil() as usize;
    let stop = start.saturating_add(len).min(left.len());
    if start >= stop {
        return;
    }
    // Partials below the Nyquist limit, each a rotating phasor (c, s) advancing by (cd, sd).
    struct Osc {
        c: f64,
        s: f64,
        cd: f64,
        sd: f64,
        amp: f64,
    }
    let mut oscs: Vec<Osc> = def
        .partials
        .iter()
        .filter(|(ratio, _)| f0 * ratio < 0.45 * rate)
        .map(|(ratio, amp)| {
            let turns = f0 * ratio / rate;
            Osc {
                c: 1.0,
                s: 0.0,
                cd: cos_turns(turns),
                sd: sin_turns(turns),
                amp: *amp,
            }
        })
        .collect();
    let angle = (e.pan.clamp(-1.0, 1.0) + 1.0) / 8.0;
    let (gl, gr) = (cos_turns(angle), sin_turns(angle));
    let gain = e.vel * def.gain;
    for (n, i) in (start..stop).enumerate() {
        let env = envelope(&def, e.dur, n as f64 / rate);
        let mut v = 0.0;
        for o in &mut oscs {
            v += o.s * o.amp;
            let c = o.c * o.cd - o.s * o.sd;
            o.s = o.s * o.cd + o.c * o.sd;
            o.c = c;
        }
        let v = v * gain * env;
        if let (Some(l), Some(r)) = (left.get_mut(i), right.get_mut(i)) {
            *l += (v * gl) as f32;
            *r += (v * gr) as f32;
        }
    }
}

struct Comb {
    buf: Vec<f32>,
    pos: usize,
    store: f32,
}

impl Comb {
    fn new(len: usize) -> Self {
        Self {
            buf: vec![0.0; len.max(1)],
            pos: 0,
            store: 0.0,
        }
    }

    fn tick(&mut self, input: f32, feedback: f32, damp: f32) -> f32 {
        let out = self.buf.get(self.pos).copied().unwrap_or(0.0);
        self.store = out * (1.0 - damp) + self.store * damp;
        if self.store.abs() < 1e-20 {
            self.store = 0.0;
        }
        if let Some(slot) = self.buf.get_mut(self.pos) {
            *slot = input + self.store * feedback;
        }
        self.pos = (self.pos + 1) % self.buf.len();
        out
    }
}

struct AllPass {
    buf: Vec<f32>,
    pos: usize,
}

impl AllPass {
    fn new(len: usize) -> Self {
        Self {
            buf: vec![0.0; len.max(1)],
            pos: 0,
        }
    }

    fn tick(&mut self, input: f32) -> f32 {
        let delayed = self.buf.get(self.pos).copied().unwrap_or(0.0);
        let out = delayed - input;
        if let Some(slot) = self.buf.get_mut(self.pos) {
            *slot = input + delayed * 0.5;
        }
        self.pos = (self.pos + 1) % self.buf.len();
        out
    }
}

/// A stereo Freeverb-style room: eight damped combs into four all-pass filters per side.
struct Room {
    combs: [Vec<Comb>; 2],
    all: [Vec<AllPass>; 2],
}

const COMB_LEN: [usize; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
const ALL_LEN: [usize; 4] = [556, 441, 341, 225];
const SPREAD: usize = 23;
const FEEDBACK: f32 = 0.86;
const DAMP: f32 = 0.35;
const WET: f32 = 0.9;
const DRY: f32 = 0.85;

impl Room {
    fn new(rate: u32) -> Self {
        let scale = |n: usize, extra: usize| {
            ((n + extra) as f64 * f64::from(rate) / 44_100.0).round() as usize
        };
        let build = |extra: usize| {
            (
                COMB_LEN
                    .iter()
                    .map(|n| Comb::new(scale(*n, extra)))
                    .collect::<Vec<_>>(),
                ALL_LEN
                    .iter()
                    .map(|n| AllPass::new(scale(*n, extra)))
                    .collect::<Vec<_>>(),
            )
        };
        let (cl, al) = build(0);
        let (cr, ar) = build(SPREAD);
        Self {
            combs: [cl, cr],
            all: [al, ar],
        }
    }

    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            let input = (*l + *r) * 0.015;
            let mut wet = [0.0f32; 2];
            for side in 0..2 {
                let mut acc = 0.0f32;
                if let Some(cs) = self.combs.get_mut(side) {
                    for c in cs {
                        acc += c.tick(input, FEEDBACK, DAMP);
                    }
                }
                if let Some(aps) = self.all.get_mut(side) {
                    for a in aps {
                        acc = a.tick(acc);
                    }
                }
                if let Some(w) = wet.get_mut(side) {
                    *w = acc;
                }
            }
            *l = *l * DRY + wet[0] * WET * 3.0;
            *r = *r * DRY + wet[1] * WET * 3.0;
        }
    }
}

impl Audio {
    /// Interleaved 16-bit samples, or one mixed channel when `mono`.
    pub fn to_pcm16(&self, mono: bool) -> Vec<i16> {
        let q = |x: f32| (f64::from(x) * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
        if mono {
            self.left
                .iter()
                .zip(&self.right)
                .map(|(l, r)| q((l + r) * 0.5))
                .collect()
        } else {
            self.left
                .iter()
                .zip(&self.right)
                .flat_map(|(l, r)| [q(*l), q(*r)])
                .collect()
        }
    }

    /// Duration in seconds.
    pub fn seconds(&self) -> f64 {
        self.left.len() as f64 / f64::from(self.rate)
    }

    /// Highest absolute sample value.
    pub fn peak(&self) -> f32 {
        self.left
            .iter()
            .chain(&self.right)
            .fold(0.0, |m, x| m.max(x.abs()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(t: f64, dur: f64, midi: f64, vel: f64, inst: Inst) -> Event {
        Event {
            t,
            dur,
            midi,
            vel,
            inst,
            pan: 0.0,
            voice: "t".into(),
        }
    }

    #[test]
    fn envelopes_start_and_end_at_zero_and_are_continuous() {
        for inst in [Inst::Pad, Inst::Bell, Inst::Sub, Inst::Glass] {
            let d = inst_def(inst);
            assert_eq!(envelope(&d, 2.0, 0.0), 0.0);
            assert_eq!(envelope(&d, 2.0, 2.0 + d.release), 0.0);
            let mut prev = 0.0;
            let dt = 0.001;
            for k in 0..((2.0 + d.release + 0.5) / dt) as usize {
                let e = envelope(&d, 2.0, k as f64 * dt);
                assert!(
                    (e - prev).abs() < 1.6 * dt / d.attack.min(d.release),
                    "{inst:?} jumps at {k}"
                );
                prev = e;
            }
        }
    }

    #[test]
    fn limiter_is_monotonic_and_bounded() {
        let mut prev = -1.0;
        for k in -2000..=2000 {
            let y = limit(f64::from(k) / 100.0);
            assert!(y.abs() <= CEILING + 1e-12);
            assert!(y >= prev - 1e-12);
            prev = y;
        }
        assert_eq!(limit(0.3), 0.3);
        assert!((limit(0.7 + 1e-9) - 0.7).abs() < 1e-6);
    }

    #[test]
    fn rendering_is_bit_for_bit_repeatable() {
        let events = vec![
            ev(0.0, 1.0, 62.0, 0.5, Inst::Pad),
            ev(0.5, 0.5, 74.3, 0.4, Inst::Bell),
            ev(1.0, 1.0, 38.0, 0.5, Inst::Sub),
        ];
        let opts = RenderOpts {
            rate: 16_000,
            length: None,
            reverb: true,
        };
        let a = render(&events, &opts).unwrap().to_pcm16(false);
        let b = render(&events, &opts).unwrap().to_pcm16(false);
        assert_eq!(a, b);
        assert!(a.iter().any(|s| s.abs() > 100));
    }

    #[test]
    fn partials_above_nyquist_are_dropped_and_bad_input_is_rejected() {
        let high = [ev(0.0, 0.5, 119.0, 1.0, Inst::Bell)];
        let a = render(
            &high,
            &RenderOpts {
                rate: 8_000,
                length: Some(1.0),
                reverb: false,
            },
        )
        .unwrap();
        assert!(a.peak() < 1.0);
        assert!(
            render(
                &[],
                &RenderOpts {
                    rate: 100,
                    ..RenderOpts::default()
                }
            )
            .is_err()
        );
        assert!(
            render(
                &[],
                &RenderOpts {
                    length: Some(1e9),
                    ..RenderOpts::default()
                }
            )
            .is_err()
        );
        assert!(
            render(
                &[],
                &RenderOpts {
                    length: Some(f64::NAN),
                    ..RenderOpts::default()
                }
            )
            .is_err()
        );
        let wild = [ev(1e12, 5.0, 60.0, 1.0, Inst::Pad)];
        assert!(
            render(
                &wild,
                &RenderOpts {
                    length: Some(1.0),
                    ..RenderOpts::default()
                }
            )
            .is_ok()
        );
    }
}
